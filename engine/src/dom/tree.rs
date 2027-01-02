use std::borrow::Cow;

use super::tokens::{Name, Nul, RawText, StartTag, Tag, Token, Tokenizer, decode_text, is_space};
use super::{Attributes, Document, Element, Namespace, NodeId, NodeKind, Quirks};

// an unclosed tag repeated through a page nests everything after it one deeper each time
pub(super) const MAX_DEPTH: usize = 512;

// what markup is read as
pub(super) enum Source {
    // a whole document, which always has its html, head and body
    Document { scripting: bool },
    // what the markup of an element holds, or of a body where there is none
    Fragment(Option<NodeId>),
    // markup as written, with no implied html, head or body
    Bare,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Parsed {
    pub(super) saw_shadow_template: bool,
    pub(super) after_head: bool,
    // whether the markup ended with an element open, or inside a tag or a comment
    pub(super) unfinished: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    InTable,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

#[derive(Clone, Copy, Debug)]
struct Open {
    id: NodeId,
    // where its children go: itself, or the contents of a template
    target: NodeId,
    // Other for svg and mathml, so that no rule for an html element matches them
    tag: Tag,
    foreign: bool,
    // html is read as such inside it, as in a foreignObject
    html_inside: bool,
    // the same for text and all but two tags, as in the text elements of mathml. in an
    // annotation-xml it holds for the svg tag alone
    text_inside: bool,
}

#[derive(Clone, Copy, Debug)]
enum Formatting {
    Marker,
    Element { id: NodeId, tag: Tag },
}

#[derive(Clone, Copy)]
struct Place {
    parent: NodeId,
    before: Option<NodeId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
}

// the html standard's tree construction, which decides what an element is put in when the
// markup leaves tags out, closes them in the wrong order or puts them where they can't be
pub(super) struct TreeBuilder<'d> {
    document: &'d mut Document,
    parent: NodeId,
    bare: bool,
    // whether nothing says what the markup goes in, which reads it as in a body
    rootless: bool,
    scripting: bool,
    context: Option<Open>,
    mode: Mode,
    stack: Vec<Open>,
    // how many elements of each tag are open, so most searches of the stack end at once
    open: [u32; super::tokens::TAG_COUNT],
    formatting: Vec<Formatting>,
    template_modes: Vec<Mode>,
    head: Option<NodeId>,
    form: Option<NodeId>,
    frameset_ok: bool,
    quirks: Quirks,
    foster: bool,
    // text read where a table allows none, which decides together whether it moves out
    table_text: String,
    skip_newline: bool,
    raw: Option<RawText>,
    saw_shadow_template: bool,
}

fn is_heading(tag: Tag) -> bool {
    matches!(
        tag,
        Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6
    )
}

fn has_implied_end(tag: Tag) -> bool {
    matches!(
        tag,
        Tag::Dd
            | Tag::Dt
            | Tag::Li
            | Tag::Optgroup
            | Tag::Option
            | Tag::P
            | Tag::Rb
            | Tag::Rp
            | Tag::Rt
            | Tag::Rtc
    )
}

// the elements that the end tag of an ordinary element never closes. the standard has search
// among them too, but chrome does not
fn is_special(open: &Open) -> bool {
    open.html_inside
        || open.text_inside
        || !matches!(
            open.tag,
            Tag::Other
                | Tag::A
                | Tag::B
                | Tag::Big
                | Tag::Code
                | Tag::Dialog
                | Tag::Em
                | Tag::Font
                | Tag::I
                | Tag::Image
                | Tag::Math
                | Tag::Nobr
                | Tag::Option
                | Tag::Optgroup
                | Tag::Rb
                | Tag::Rp
                | Tag::Rt
                | Tag::Rtc
                | Tag::Ruby
                | Tag::S
                | Tag::Search
                | Tag::Small
                | Tag::Span
                | Tag::Strike
                | Tag::Strong
                | Tag::Sub
                | Tag::Sup
                | Tag::Svg
                | Tag::Tt
                | Tag::U
                | Tag::Var
        )
}

fn bounds(scope: Scope, open: &Open) -> bool {
    match open.tag {
        Tag::Html | Tag::Table | Tag::Template => true,
        _ if scope == Scope::Table => false,
        Tag::Applet
        | Tag::Caption
        | Tag::Marquee
        | Tag::Object
        | Tag::Select
        | Tag::Td
        | Tag::Th => true,
        Tag::Button => scope == Scope::Button,
        Tag::Ol | Tag::Ul => scope == Scope::ListItem,
        _ => open.html_inside || open.text_inside,
    }
}

// html tags that end the svg or mathml they stand in
fn leaves_foreign(tag: Tag, attrs: &Attributes) -> bool {
    match tag {
        Tag::B
        | Tag::Big
        | Tag::Blockquote
        | Tag::Body
        | Tag::Br
        | Tag::Center
        | Tag::Code
        | Tag::Dd
        | Tag::Div
        | Tag::Dl
        | Tag::Dt
        | Tag::Em
        | Tag::Embed
        | Tag::Head
        | Tag::Hr
        | Tag::I
        | Tag::Img
        | Tag::Li
        | Tag::Listing
        | Tag::Menu
        | Tag::Meta
        | Tag::Nobr
        | Tag::Ol
        | Tag::P
        | Tag::Pre
        | Tag::Ruby
        | Tag::S
        | Tag::Small
        | Tag::Span
        | Tag::Strong
        | Tag::Strike
        | Tag::Sub
        | Tag::Sup
        | Tag::Table
        | Tag::Tt
        | Tag::U
        | Tag::Ul
        | Tag::Var => true,
        Tag::Font => ["color", "face", "size"]
            .iter()
            .any(|name| attrs.contains_key(name)),
        tag => is_heading(tag),
    }
}

// the svg names that are not all lower case
#[rustfmt::skip]
const SVG_TAGS: &[&str] = &[
    "altGlyph", "altGlyphDef", "altGlyphItem", "animateColor", "animateMotion",
    "animateTransform", "clipPath", "feBlend", "feColorMatrix", "feComponentTransfer",
    "feComposite", "feConvolveMatrix", "feDiffuseLighting", "feDisplacementMap",
    "feDistantLight", "feDropShadow", "feFlood", "feFuncA", "feFuncB", "feFuncG", "feFuncR",
    "feGaussianBlur", "feImage", "feMerge", "feMergeNode", "feMorphology", "feOffset",
    "fePointLight", "feSpecularLighting", "feSpotLight", "feTile", "feTurbulence",
    "foreignObject", "glyphRef", "linearGradient", "radialGradient", "textPath",
];
#[rustfmt::skip]
const SVG_ATTRIBUTES: &[&str] = &[
    "attributeName", "attributeType", "baseFrequency", "baseProfile", "calcMode",
    "clipPathUnits", "diffuseConstant", "edgeMode", "filterUnits", "glyphRef",
    "gradientTransform", "gradientUnits", "kernelMatrix", "kernelUnitLength", "keyPoints",
    "keySplines", "keyTimes", "lengthAdjust", "limitingConeAngle", "markerHeight",
    "markerUnits", "markerWidth", "maskContentUnits", "maskUnits", "numOctaves", "pathLength",
    "patternContentUnits", "patternTransform", "patternUnits", "pointsAtX", "pointsAtY",
    "pointsAtZ", "preserveAlpha", "preserveAspectRatio", "primitiveUnits", "refX", "refY",
    "repeatCount", "repeatDur", "requiredExtensions", "requiredFeatures", "specularConstant",
    "specularExponent", "spreadMethod", "startOffset", "stdDeviation", "stitchTiles",
    "surfaceScale", "systemLanguage", "tableValues", "targetX", "targetY", "textLength",
    "viewBox", "viewTarget", "xChannelSelector", "yChannelSelector", "zoomAndPan",
];

// whether a name is one of those, written as it should be
pub(crate) fn is_mixed_case_name(name: &str) -> bool {
    name.bytes().any(|byte| byte.is_ascii_uppercase())
        && (SVG_TAGS.contains(&name) || SVG_ATTRIBUTES.contains(&name))
}

fn written_name(known: &[&'static str], name: &str) -> Option<&'static str> {
    known
        .iter()
        .copied()
        .find(|known| known.eq_ignore_ascii_case(name))
}

fn foreign_attributes(namespace: Namespace, attrs: Attributes) -> Attributes {
    let known: &[&str] = match namespace {
        Namespace::Html => return attrs,
        Namespace::Svg => SVG_ATTRIBUTES,
        Namespace::MathMl => &["definitionURL"],
    };
    if !attrs.keys().any(|name| written_name(known, name).is_some()) {
        return attrs;
    }
    attrs
        .into_iter()
        .map(|(name, value)| match written_name(known, &name) {
            Some(written) => (written.to_string(), value),
            None => (name, value),
        })
        .collect()
}

fn html_inside(namespace: Namespace, name: &str, attrs: &Attributes) -> bool {
    match namespace {
        Namespace::Html => false,
        Namespace::Svg => matches!(name, "foreignObject" | "desc" | "title"),
        Namespace::MathMl => {
            name == "annotation-xml"
                && attrs.get("encoding").is_some_and(|encoding| {
                    encoding.eq_ignore_ascii_case("text/html")
                        || encoding.eq_ignore_ascii_case("application/xhtml+xml")
                })
        }
    }
}

fn text_inside(namespace: Namespace, name: &str) -> bool {
    namespace == Namespace::MathMl
        && matches!(name, "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml")
}

fn raw_text_of(tag: Tag, scripting: bool) -> Option<RawText> {
    Some(match tag {
        Tag::Title | Tag::Textarea => RawText::WithReferences,
        Tag::Style | Tag::Xmp | Tag::Iframe | Tag::Noembed | Tag::Noframes => RawText::Plain,
        Tag::Noscript if scripting => RawText::Plain,
        Tag::Script => RawText::Script,
        Tag::Plaintext => RawText::Rest,
        _ => return None,
    })
}

impl<'d> TreeBuilder<'d> {
    pub(super) fn new(document: &'d mut Document, parent: NodeId, source: &Source) -> Self {
        let mut builder = Self {
            document,
            parent,
            bare: matches!(source, Source::Bare),
            rootless: matches!(source, Source::Bare | Source::Fragment(None)),
            scripting: !matches!(source, Source::Document { scripting: false }),
            context: None,
            mode: Mode::Initial,
            stack: Vec::new(),
            open: [0; super::tokens::TAG_COUNT],
            formatting: Vec::new(),
            template_modes: Vec::new(),
            head: None,
            form: None,
            frameset_ok: true,
            quirks: Quirks::None,
            foster: false,
            table_text: String::new(),
            skip_newline: false,
            raw: None,
            saw_shadow_template: false,
        };
        if !matches!(source, Source::Document { .. }) {
            // the root stands for the html element the rules put a fragment in
            builder.push(Open {
                id: parent,
                target: parent,
                tag: Tag::Html,
                foreign: false,
                html_inside: false,
                text_inside: false,
            });
            builder.mode = Mode::InBody;
        }
        if let Source::Fragment(Some(context)) = source {
            builder.set_context(*context);
        }
        builder
    }

    fn set_context(&mut self, context: NodeId) {
        let Some(element) = self.document.element(context) else {
            return;
        };
        let foreign = element.namespace != Namespace::Html;
        let tag = match foreign {
            true => Tag::Other,
            false => Tag::of(&element.name),
        };
        self.context = Some(Open {
            id: context,
            target: context,
            tag,
            foreign,
            html_inside: html_inside(element.namespace, &element.name, &element.attrs),
            text_inside: text_inside(element.namespace, &element.name),
        });
        let root = self.document.tree_root(context);
        self.quirks = self.document.quirks_of(root);
        // what a template holds belongs to a document that runs no scripts
        self.scripting = tag != Tag::Template && self.document.runs_scripts(root);
        self.raw = raw_text_of(tag, self.scripting);
        if tag == Tag::Template {
            self.template_modes.push(Mode::InTemplate);
        }
        self.form = std::iter::once(context)
            .chain(self.document.ancestors(context))
            .find(|&node| {
                self.document.element(node).is_some_and(|element| {
                    element.namespace == Namespace::Html && element.name == "form"
                })
            });
        self.reset_mode();
    }

    pub(super) fn read(mut self, source: &str) -> Parsed {
        let mut tokens = Tokenizer::new(source);
        if let Some(kind) = self.raw.take() {
            // the text of a fragment's context has no end tag to end at
            let text = tokens.rest(kind);
            self.insert_text(&text);
        }
        loop {
            if let Some(kind) = self.raw.take() {
                let name = self.current().name();
                let (text, closed) = tokens.raw_text(kind, name);
                let text = match std::mem::take(&mut self.skip_newline) {
                    true => text.strip_prefix('\n').unwrap_or(&text),
                    false => &text,
                };
                if kind == RawText::Rest {
                    if !text.is_empty() {
                        self.body_text(text);
                    }
                    break;
                }
                self.insert_text(text);
                self.pop();
                if !closed {
                    break;
                }
            }
            let foreign = self.adjusted_current().is_some_and(|open| open.foreign);
            let Some(token) = tokens.next(foreign) else {
                break;
            };
            self.token(token);
        }
        self.flush_table_text();
        let unfinished = tokens.cut_short || self.stack.len() > 1;
        let after_head = self.mode == Mode::AfterHead;
        self.finish();
        Parsed {
            saw_shadow_template: self.saw_shadow_template,
            after_head,
            unfinished,
        }
    }

    // a whole document always has its html, head and body, unless it is made of frames
    fn finish(&mut self) {
        while self.has(Tag::Template) {
            self.end_template();
        }
        if matches!(
            self.mode,
            Mode::Initial
                | Mode::BeforeHtml
                | Mode::BeforeHead
                | Mode::InHead
                | Mode::InHeadNoscript
                | Mode::AfterHead
        ) {
            self.leave_for_body();
        }
        if !self.rootless && self.context.is_none() {
            self.document.set_quirks(self.parent, self.quirks);
        }
    }

    // builds what is missing up to the body
    fn leave_for_body(&mut self) {
        if matches!(self.mode, Mode::Initial) {
            self.quirks = Quirks::Full;
            self.mode = Mode::BeforeHtml;
        }
        if self.mode == Mode::BeforeHtml {
            self.imply(Tag::Html);
            self.mode = Mode::BeforeHead;
        }
        if self.mode == Mode::BeforeHead {
            self.head = Some(self.imply(Tag::Head));
            self.mode = Mode::InHead;
        }
        while matches!(self.mode, Mode::InHead | Mode::InHeadNoscript) {
            self.leave_head();
        }
        if self.mode == Mode::AfterHead {
            self.imply(Tag::Body);
            self.mode = Mode::InBody;
        }
    }

    // out of a noscript into the head around it, or out of the head
    fn leave_head(&mut self) {
        self.pop();
        self.mode = match self.mode {
            Mode::InHeadNoscript => Mode::InHead,
            _ => Mode::AfterHead,
        };
    }

    fn token(&mut self, token: Token) {
        match token {
            Token::Text { source, cdata } => {
                let skip = std::mem::take(&mut self.skip_newline);
                let foreign = self.is_foreign_for_text();
                let nul = if foreign { Nul::Replaced } else { Nul::Dropped };
                let text = match cdata {
                    true => Cow::Owned(source.replace('\0', "\u{fffd}")),
                    false => decode_text(source, nul),
                };
                let text = match skip {
                    true => text.strip_prefix('\n').unwrap_or(&text),
                    false => &text,
                };
                match text {
                    "" => {}
                    _ if foreign => {
                        self.flush_table_text();
                        if !text.bytes().all(is_space) {
                            self.frameset_ok = false;
                        }
                        self.insert_text(text);
                    }
                    _ => self.text(text),
                }
            }
            Token::Start(tag) => {
                self.skip_newline = false;
                self.flush_table_text();
                if self.is_foreign_for(tag.name.tag, tag.name.as_str()) {
                    self.start_foreign(tag);
                } else {
                    self.start(self.mode, tag);
                }
            }
            Token::End(name) => {
                self.skip_newline = false;
                self.flush_table_text();
                if self.adjusted_current().is_some_and(|open| open.foreign) {
                    self.end_foreign(&name);
                } else {
                    self.end(self.mode, &name);
                }
            }
            Token::Comment(text) => {
                self.skip_newline = false;
                self.flush_table_text();
                self.comment(text);
            }
            Token::Doctype { doctype, quirks } => {
                self.skip_newline = false;
                self.flush_table_text();
                if self.mode == Mode::Initial {
                    let kind = NodeKind::Doctype(doctype);
                    let id = self.document.allocate_inner(kind, false);
                    let place = Place {
                        parent: self.parent,
                        before: None,
                    };
                    self.attach(place, id);
                    self.quirks = quirks;
                    self.mode = Mode::BeforeHtml;
                }
            }
        }
    }

    // the stack of open elements

    fn push(&mut self, open: Open) {
        self.open[open.tag as usize] += 1;
        self.stack.push(open);
    }

    fn pop(&mut self) -> Option<Open> {
        let open = self.stack.pop()?;
        self.open[open.tag as usize] -= 1;
        Some(open)
    }

    fn truncate(&mut self, length: usize) {
        while self.stack.len() > length {
            self.pop();
        }
    }

    fn take(&mut self, index: usize) {
        let open = self.stack.remove(index);
        self.open[open.tag as usize] -= 1;
    }

    fn put(&mut self, index: usize, open: Open) {
        self.open[open.tag as usize] += 1;
        self.stack.insert(index, open);
    }

    fn has(&self, tag: Tag) -> bool {
        self.open[tag as usize] > 0
    }

    fn current(&self) -> Tag {
        self.stack.last().map_or(Tag::Other, |open| open.tag)
    }

    // the current node, or what a fragment is for while nothing in it is open
    fn adjusted_current(&self) -> Option<Open> {
        match self.stack.len() {
            1 if self.context.is_some() => self.context,
            _ => self.stack.last().copied(),
        }
    }

    fn position(&self, id: NodeId) -> Option<usize> {
        self.stack.iter().rposition(|open| open.id == id)
    }

    // where the nearest open element with one of the tags is, when none that bounds the scope
    // stands between
    fn find_in_scope(&self, scope: Scope, tags: &[Tag]) -> Option<usize> {
        if !tags.iter().any(|&tag| self.has(tag)) {
            return None;
        }
        for (index, open) in self.stack.iter().enumerate().rev() {
            if tags.contains(&open.tag) {
                return Some(index);
            }
            if bounds(scope, open) {
                return None;
            }
        }
        None
    }

    fn in_scope(&self, tag: Tag) -> bool {
        self.find_in_scope(Scope::Default, &[tag]).is_some()
    }

    fn in_table_scope(&self, tag: Tag) -> bool {
        self.find_in_scope(Scope::Table, &[tag]).is_some()
    }

    fn pop_through(&mut self, tag: Tag) {
        while let Some(open) = self.pop() {
            if open.tag == tag {
                break;
            }
        }
    }

    // closes everything inside the nearest element with one of the tags, which stop at the
    // root and at a template
    fn clear_to(&mut self, tags: &[Tag]) {
        while !tags.contains(&self.current())
            && !matches!(self.current(), Tag::Html | Tag::Template)
        {
            self.pop();
        }
    }

    fn imply_ends(&mut self, except: Tag) {
        while has_implied_end(self.current()) && self.current() != except {
            self.pop();
        }
    }

    // a template ends more than the other elements do, as its own rows and cells may be open
    fn imply_ends_thoroughly(&mut self) {
        while has_implied_end(self.current())
            || matches!(
                self.current(),
                Tag::Caption
                    | Tag::Colgroup
                    | Tag::Tbody
                    | Tag::Td
                    | Tag::Tfoot
                    | Tag::Th
                    | Tag::Thead
                    | Tag::Tr
            )
        {
            self.pop();
        }
    }

    fn close_paragraph(&mut self) {
        if let Some(index) = self.find_in_scope(Scope::Button, &[Tag::P]) {
            self.truncate(index);
        }
    }

    fn reset_mode(&mut self) {
        self.mode = self.fitting_mode();
    }

    // the mode that fits the elements still open
    fn fitting_mode(&self) -> Mode {
        for (index, open) in self.stack.iter().enumerate().rev() {
            let last = index == 0;
            let tag = match self.context {
                Some(context) if last => context.tag,
                _ => open.tag,
            };
            match tag {
                Tag::Td | Tag::Th if !last => return Mode::InCell,
                Tag::Tr => return Mode::InRow,
                Tag::Tbody | Tag::Thead | Tag::Tfoot => return Mode::InTableBody,
                Tag::Caption => return Mode::InCaption,
                Tag::Colgroup => return Mode::InColumnGroup,
                Tag::Table => return Mode::InTable,
                Tag::Template => {
                    return self.template_modes.last().copied().unwrap_or(Mode::InBody);
                }
                Tag::Head if !last && !self.bare => return Mode::InHead,
                Tag::Body => return Mode::InBody,
                Tag::Frameset => return Mode::InFrameset,
                Tag::Html if self.head.is_none() => return Mode::BeforeHead,
                Tag::Html => return Mode::AfterHead,
                _ => {}
            }
        }
        Mode::InBody
    }

    // building nodes

    // where a new node goes: into the current element, or out in front of the table when it
    // can't be in it
    fn place(&self) -> Place {
        match self.stack.last() {
            Some(open) => self.place_in(open),
            None => Place {
                parent: self.parent,
                before: None,
            },
        }
    }

    fn place_in(&self, open: &Open) -> Place {
        let inside = |open: &Open| Place {
            parent: open.target,
            before: None,
        };
        if !self.foster
            || !matches!(
                open.tag,
                Tag::Table | Tag::Tbody | Tag::Tfoot | Tag::Thead | Tag::Tr
            )
        {
            return inside(open);
        }
        let last = self
            .stack
            .iter()
            .rposition(|open| matches!(open.tag, Tag::Table | Tag::Template));
        match last {
            Some(index) if self.stack[index].tag == Tag::Table => {
                let table = self.stack[index].id;
                match self.document.parent(table) {
                    Some(parent) => Place {
                        parent,
                        before: Some(table),
                    },
                    None => inside(&self.stack[index - 1]),
                }
            }
            Some(index) => inside(&self.stack[index]),
            None => inside(&self.stack[0]),
        }
    }

    fn attach(&mut self, place: Place, node: NodeId) {
        let Some(before) = place.before else {
            // elements past the depth other browsers stop at go beside each other, in the
            // parent of the one that is open
            let parent = match self.document.parent(place.parent) {
                Some(parent) if self.stack.len() >= MAX_DEPTH => parent,
                _ => place.parent,
            };
            self.document.append_raw(parent, node);
            return;
        };
        if let Some(data) = self.document.data_mut(node) {
            data.parent = Some(place.parent);
        }
        if let Some(data) = self.document.listing_mut(place.parent) {
            // a table being read is the last child, or near it
            let index = data
                .children
                .iter()
                .rposition(|&child| child == before)
                .unwrap_or(data.children.len());
            data.children.insert(index, node);
        }
        self.document.follow_direction_of(place.parent, &[node]);
    }

    fn detach(&mut self, node: NodeId) {
        let Some(parent) = self.document.parent(node) else {
            return;
        };
        if let Some(data) = self.document.listing_mut(parent)
            && let Some(index) = data.children.iter().rposition(|&child| child == node)
        {
            data.children.remove(index);
        }
        if let Some(data) = self.document.data_mut(node) {
            data.parent = None;
        }
        self.document.follow_direction_of(parent, &[node]);
    }

    fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let place = self.place();
        let children = self.document.children(place.parent);
        let previous = match place.before {
            None => children.last(),
            Some(before) => children
                .iter()
                .rposition(|&child| child == before)
                .and_then(|index| children.get(index.checked_sub(1)?)),
        }
        .copied()
        .filter(|&node| self.document.is_text(node));
        // characters after a text node join it, as when an ignored tag stood between them
        if let Some(previous) = previous {
            if let Some(NodeKind::Text(existing)) =
                self.document.data_mut(previous).map(|data| &mut data.kind)
            {
                existing.push_str(text);
            }
            if !self.document.has_bidi_content && super::text_has_bidi_trigger(text) {
                self.document.has_bidi_content = true;
            }
            self.document.follow_direction(previous);
            return;
        }
        // a document holds no text of its own
        if self.stack.is_empty() {
            return;
        }
        let id = self
            .document
            .allocate_inner(NodeKind::Text(text.to_string()), false);
        self.attach(place, id);
    }

    fn comment(&mut self, text: String) {
        let id = self.document.allocate_inner(NodeKind::Comment(text), false);
        let place = match self.mode {
            _ if self.adjusted_current().is_some_and(|open| open.foreign) => self.place(),
            Mode::Initial | Mode::BeforeHtml | Mode::AfterAfterBody | Mode::AfterAfterFrameset => {
                Place {
                    parent: self.parent,
                    before: None,
                }
            }
            Mode::AfterBody => Place {
                parent: self.stack[0].target,
                before: None,
            },
            _ => self.place(),
        };
        self.attach(place, id);
    }

    fn create(&mut self, namespace: Namespace, name: String, attrs: Attributes) -> NodeId {
        let script = name == "script";
        // parser-created children attach immediately; only detached roots belong in orphans
        let id = self.document.allocate_inner(
            NodeKind::Element(Element {
                name,
                namespace,
                attrs,
            }),
            false,
        );
        // a script in a template of the page itself is a master copy, which each clone runs
        if script && !(self.parent == self.document.root.get() && self.in_plain_template()) {
            self.document.started_scripts.insert(id);
        }
        id
    }

    // declarative shadow roots start as templates too, but their content belongs to the page
    fn in_plain_template(&self) -> bool {
        self.has(Tag::Template)
            && self.stack.iter().any(|open| {
                open.tag == Tag::Template
                    && self
                        .document
                        .element(open.id)
                        .is_some_and(|element| element.attr("shadowrootmode").is_none())
            })
    }

    // puts a new html element in the page and leaves it open
    fn insert(&mut self, name: Name, attrs: Attributes) -> NodeId {
        let tag = name.tag;
        let place = self.place();
        let id = self.create(Namespace::Html, name.into_string(), attrs);
        self.attach(place, id);
        let mut target = id;
        if tag == Tag::Template {
            target = self.document.allocate_inner(NodeKind::Fragment, false);
            self.document.hold_template_content(id, target);
            self.saw_shadow_template |= self
                .document
                .element(id)
                .is_some_and(|element| element.attr("shadowrootmode").is_some());
        } else if matches!(
            tag,
            Tag::Button | Tag::Input | Tag::Select | Tag::Textarea | Tag::Fieldset | Tag::Object
        ) {
            self.own_control(id);
        }
        self.push(Open {
            id,
            target,
            tag,
            foreign: false,
            html_inside: false,
            text_inside: false,
        });
        id
    }

    // a control belongs to the form that was open where it was read, though the tree may keep
    // them apart, as with a form written between a table and its rows
    fn own_control(&mut self, control: NodeId) {
        if let Some(form) = self.form
            && !self.has(Tag::Template)
            && !self.document.is_inclusive_ancestor(form, control)
            && self.document.tree_root(form) == self.document.tree_root(control)
        {
            self.document.parsed_forms.insert(control, form);
        }
    }

    // puts in an element that holds nothing, so is never open
    fn insert_void(&mut self, name: Name, attrs: Attributes) {
        self.insert(name, attrs);
        self.pop();
    }

    fn imply(&mut self, tag: Tag) -> NodeId {
        self.insert(Name::tagged(tag), Attributes::new())
    }

    fn insert_foreign(&mut self, namespace: Namespace, tag: StartTag) {
        let name = tag.name.into_string();
        let name = match namespace {
            Namespace::Svg => written_name(SVG_TAGS, &name).map_or(name, str::to_string),
            _ => name,
        };
        let attrs = foreign_attributes(namespace, tag.attrs);
        let html_inside = html_inside(namespace, &name, &attrs);
        let text_inside = text_inside(namespace, &name);
        let place = self.place();
        let id = self.create(namespace, name, attrs);
        self.attach(place, id);
        if !tag.self_closing {
            self.push(Open {
                id,
                target: id,
                tag: Tag::Other,
                foreign: true,
                html_inside,
                text_inside,
            });
        }
    }

    fn insert_raw(&mut self, tag: StartTag) {
        self.raw = raw_text_of(tag.name.tag, self.scripting);
        // an empty element of bare markup, such as an svg's own style, has no text after it
        if self.bare && tag.self_closing {
            self.raw = None;
            return self.insert_void(tag.name, tag.attrs);
        }
        self.insert(tag.name, tag.attrs);
    }

    fn merge_attributes(&mut self, id: NodeId, attrs: Attributes) {
        if attrs.id_value().is_some() {
            self.document.element_ids.take();
        }
        let mut mentions_cv = false;
        let mut mentions_bidi = false;
        let mut mentions_timeline = false;
        if let Some(NodeKind::Element(element)) =
            self.document.data_mut(id).map(|data| &mut data.kind)
        {
            for (name, value) in attrs {
                if name == "style" {
                    mentions_cv |= super::style_mentions_content_visibility(&value);
                    mentions_timeline |= super::style_mentions_scroll_timeline(&value);
                    mentions_bidi |= super::style_mentions_bidi(&value);
                }
                mentions_bidi |= name == "dir";
                element.attrs.insert_missing(name, value);
            }
            let directed = element.is_auto_directed();
            self.document.has_auto_direction |= directed;
        }
        self.document.has_inline_content_visibility |= mentions_cv;
        self.document.has_inline_scroll_timeline |= mentions_timeline;
        self.document.has_bidi_content |= mentions_bidi;
    }

    // formatting elements, which are opened again after a block closes them

    fn format(&mut self, tag: StartTag) {
        self.reopen_formatting();
        let kind = tag.name.tag;
        let id = self.insert(tag.name, tag.attrs);
        self.remember_formatting(id, kind);
    }

    // only the last three of the same kind are kept
    fn remember_formatting(&mut self, id: NodeId, tag: Tag) {
        let mut same = 0;
        let mut earliest = None;
        for (index, entry) in self.formatting.iter().enumerate().rev() {
            let Formatting::Element {
                id: other,
                tag: other_tag,
            } = *entry
            else {
                break;
            };
            if other_tag == tag
                && self.document.element(other).map(|element| &element.attrs)
                    == self.document.element(id).map(|element| &element.attrs)
            {
                same += 1;
                earliest = Some(index);
            }
        }
        if let Some(index) = earliest.filter(|_| same >= 3) {
            self.formatting.remove(index);
        }
        self.formatting.push(Formatting::Element { id, tag });
    }

    fn clear_formatting(&mut self) {
        while let Some(entry) = self.formatting.pop() {
            if matches!(entry, Formatting::Marker) {
                break;
            }
        }
    }

    fn is_open(&self, entry: &Formatting) -> bool {
        match entry {
            Formatting::Marker => true,
            Formatting::Element { id, tag } => self.has(*tag) && self.position(*id).is_some(),
        }
    }

    fn reopen_formatting(&mut self) {
        let mut first = self.formatting.len();
        while first > 0 && !self.is_open(&self.formatting[first - 1]) {
            first -= 1;
        }
        for index in first..self.formatting.len() {
            if let Formatting::Element { id, tag } = self.formatting[index] {
                let id = self.insert(Name::tagged(tag), self.attributes_of(id));
                self.formatting[index] = Formatting::Element { id, tag };
            }
        }
    }

    fn attributes_of(&self, id: NodeId) -> Attributes {
        self.document
            .element(id)
            .map_or_else(Attributes::new, |element| element.attrs.clone())
    }

    fn formatted(&self, id: NodeId) -> Option<usize> {
        self.formatting.iter().rposition(
            |entry| matches!(entry, Formatting::Element { id: other, .. } if *other == id),
        )
    }

    fn last_formatting(&self, tag: Tag) -> Option<(usize, NodeId)> {
        for (index, entry) in self.formatting.iter().enumerate().rev() {
            match *entry {
                Formatting::Marker => return None,
                Formatting::Element { id, tag: other } if other == tag => {
                    return Some((index, id));
                }
                Formatting::Element { .. } => {}
            }
        }
        None
    }

    // the standard's adoption agency: ends a formatting element whose end tag comes while
    // blocks opened inside it are still open, which take copies of it along
    fn end_formatting(&mut self, tag: Tag) {
        if self.current() == tag
            && let Some(top) = self.stack.last()
            && self.formatted(top.id).is_none()
        {
            self.pop();
            return;
        }
        for _ in 0..8 {
            let Some((entry, element)) = self.last_formatting(tag) else {
                self.end_ordinary(&Name::tagged(tag));
                return;
            };
            let Some(position) = self.position(element) else {
                self.formatting.remove(entry);
                return;
            };
            if self.stack[position + 1..]
                .iter()
                .any(|open| bounds(Scope::Default, open))
            {
                return;
            }
            let block = self.stack[position + 1..]
                .iter()
                .position(is_special)
                .map(|found| position + 1 + found);
            let Some(block) = block else {
                self.truncate(position);
                self.formatting.remove(entry);
                return;
            };
            self.adopt(entry, element, tag, position, block);
        }
    }

    // one round of it, for the block furthest out inside the formatting element
    fn adopt(
        &mut self,
        entry: usize,
        element: NodeId,
        tag: Tag,
        position: usize,
        mut block: usize,
    ) {
        let furthest = self.stack[block];
        let mut bookmark = entry + 1;
        let mut last = furthest.id;
        let mut index = block;
        let mut steps = 0;
        loop {
            index -= 1;
            if index == position {
                break;
            }
            steps += 1;
            let node = self.stack[index];
            let mut listed = self.formatted(node.id);
            if steps > 3
                && let Some(at) = listed.take()
            {
                self.formatting.remove(at);
                if at < bookmark {
                    bookmark -= 1;
                }
            }
            let Some(listed) = listed else {
                self.take(index);
                block -= 1;
                continue;
            };
            let copy = self.create(
                Namespace::Html,
                node.tag.name().to_string(),
                self.attributes_of(node.id),
            );
            self.formatting[listed] = Formatting::Element {
                id: copy,
                tag: node.tag,
            };
            self.stack[index] = Open {
                id: copy,
                target: copy,
                ..node
            };
            if last == furthest.id {
                bookmark = listed + 1;
            }
            self.detach(last);
            self.document.append_raw(copy, last);
            last = copy;
        }
        self.detach(last);
        let place = self.place_in(&self.stack[position - 1]);
        self.attach(place, last);
        let copy = self.create(
            Namespace::Html,
            tag.name().to_string(),
            self.attributes_of(element),
        );
        self.move_children(furthest.target, copy);
        self.document.append_raw(furthest.target, copy);
        self.formatting
            .insert(bookmark, Formatting::Element { id: copy, tag });
        if let Some(old) = self.formatted(element) {
            self.formatting.remove(old);
        }
        self.put(
            block + 1,
            Open {
                id: copy,
                target: copy,
                tag,
                foreign: false,
                html_inside: false,
                text_inside: false,
            },
        );
        self.take(position);
    }

    fn move_children(&mut self, from: NodeId, to: NodeId) {
        let children = match self.document.listing_mut(from) {
            Some(data) => std::mem::take(&mut data.children),
            None => return,
        };
        for &child in &children {
            if let Some(data) = self.document.data_mut(child) {
                data.parent = Some(to);
            }
        }
        if let Some(data) = self.document.listing_mut(to) {
            data.children = children;
        }
    }

    // svg and mathml

    fn is_foreign_for_text(&self) -> bool {
        self.adjusted_current()
            .is_some_and(|open| open.foreign && !self.reads_html(&open))
    }

    fn reads_html(&self, open: &Open) -> bool {
        open.html_inside || open.text_inside && !self.is_annotation(open)
    }

    fn is_annotation(&self, open: &Open) -> bool {
        self.document
            .element(open.id)
            .is_some_and(|element| element.name == "annotation-xml")
    }

    fn is_foreign_for(&self, tag: Tag, name: &str) -> bool {
        let Some(open) = self.adjusted_current().filter(|open| open.foreign) else {
            return false;
        };
        if open.html_inside {
            return false;
        }
        match open.text_inside {
            true if self.is_annotation(&open) => tag != Tag::Svg,
            true => matches!(name, "mglyph" | "malignmark"),
            false => true,
        }
    }

    fn start_foreign(&mut self, tag: StartTag) {
        if !self.bare && leaves_foreign(tag.name.tag, &tag.attrs) {
            self.leave_foreign();
            return self.start(self.mode, tag);
        }
        let namespace = self
            .adjusted_current()
            .and_then(|open| self.document.element(open.id))
            .map_or(Namespace::Html, |element| element.namespace);
        self.insert_foreign(namespace, tag);
    }

    fn leave_foreign(&mut self) {
        while let Some(open) = self.stack.last()
            && open.foreign
            && !self.reads_html(open)
        {
            self.pop();
        }
    }

    fn end_foreign(&mut self, name: &Name) {
        if !self.bare && matches!(name.tag, Tag::Br | Tag::P) {
            self.leave_foreign();
            return self.end(self.mode, name);
        }
        if self.stack.len() == 1 {
            return;
        }
        for index in (0..self.stack.len()).rev() {
            let open = self.stack[index];
            if !open.foreign {
                return self.end(self.mode, name);
            }
            if self
                .document
                .element(open.id)
                .is_some_and(|element| element.name.eq_ignore_ascii_case(name.as_str()))
            {
                return self.truncate(index);
            }
        }
    }

    // text

    fn flush_table_text(&mut self) {
        if self.table_text.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.table_text);
        if text.bytes().all(is_space) {
            self.insert_text(&text);
        } else {
            self.foster = true;
            self.body_text(&text);
            self.foster = false;
        }
        self.table_text = text;
        self.table_text.clear();
    }

    fn body_text(&mut self, text: &str) {
        self.reopen_formatting();
        self.insert_text(text);
        if self.frameset_ok && !text.bytes().all(is_space) {
            self.frameset_ok = false;
        }
    }

    fn text(&mut self, text: &str) {
        match self.mode {
            Mode::InBody | Mode::InCaption | Mode::InCell | Mode::InTemplate => {
                return self.body_text(text);
            }
            Mode::InTable | Mode::InTableBody | Mode::InRow => {
                if matches!(
                    self.current(),
                    Tag::Table | Tag::Tbody | Tag::Template | Tag::Tfoot | Tag::Thead | Tag::Tr
                ) {
                    self.table_text.push_str(text);
                } else {
                    self.foster = true;
                    self.body_text(text);
                    self.foster = false;
                }
                return;
            }
            Mode::InFrameset | Mode::AfterFrameset | Mode::AfterAfterFrameset => {
                return self.insert_spaces(text);
            }
            _ => {}
        }
        let space = text
            .bytes()
            .position(|byte| !is_space(byte))
            .unwrap_or(text.len());
        let (space, rest) = text.split_at(space);
        match self.mode {
            Mode::Initial | Mode::BeforeHtml | Mode::BeforeHead => {
                // white space before the head is dropped
                if !rest.is_empty() {
                    self.leave_for_body();
                    self.text(rest);
                }
            }
            Mode::InHead | Mode::InHeadNoscript | Mode::AfterHead => {
                self.insert_text(space);
                if !rest.is_empty() {
                    self.leave_for_body();
                    self.text(rest);
                }
            }
            Mode::InColumnGroup => {
                if self.current() != Tag::Colgroup {
                    return self.insert_spaces(text);
                }
                self.insert_text(space);
                if !rest.is_empty() {
                    self.pop();
                    self.mode = Mode::InTable;
                    self.text(rest);
                }
            }
            Mode::AfterBody | Mode::AfterAfterBody => {
                if rest.is_empty() {
                    self.body_text(text);
                } else {
                    self.body_text(space);
                    self.mode = Mode::InBody;
                    self.text(rest);
                }
            }
            _ => unreachable!(),
        }
    }

    // all of a text that some places keep
    fn insert_spaces(&mut self, text: &str) {
        let spaces: String = text
            .chars()
            .filter(|ch| u8::try_from(*ch).is_ok_and(is_space))
            .collect();
        self.insert_text(&spaces);
    }

    // start tags

    fn start(&mut self, mode: Mode, tag: StartTag) {
        let kind = tag.name.tag;
        match mode {
            Mode::Initial => {
                self.quirks = Quirks::Full;
                self.mode = Mode::BeforeHtml;
                self.start(Mode::BeforeHtml, tag);
            }
            Mode::BeforeHtml => {
                self.mode = Mode::BeforeHead;
                if kind == Tag::Html {
                    self.insert(tag.name, tag.attrs);
                } else {
                    self.imply(Tag::Html);
                    self.start(Mode::BeforeHead, tag);
                }
            }
            Mode::BeforeHead => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Head => {
                    self.head = Some(self.insert(tag.name, tag.attrs));
                    self.mode = Mode::InHead;
                }
                _ => {
                    self.head = Some(self.imply(Tag::Head));
                    self.mode = Mode::InHead;
                    self.start(Mode::InHead, tag);
                }
            },
            Mode::InHead => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Base
                | Tag::Basefont
                | Tag::Bgsound
                | Tag::Link
                | Tag::Meta
                | Tag::Title
                | Tag::Noframes
                | Tag::Style
                | Tag::Script
                | Tag::Template => self.start_head_content(tag),
                Tag::Noscript if self.scripting => self.insert_raw(tag),
                Tag::Noscript => {
                    self.insert(tag.name, tag.attrs);
                    self.mode = Mode::InHeadNoscript;
                }
                Tag::Head => {}
                _ => {
                    self.leave_head();
                    self.start(Mode::AfterHead, tag);
                }
            },
            Mode::InHeadNoscript => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Basefont
                | Tag::Bgsound
                | Tag::Link
                | Tag::Meta
                | Tag::Noframes
                | Tag::Style => self.start_head_content(tag),
                Tag::Head | Tag::Noscript => {}
                _ => {
                    self.leave_head();
                    self.start(Mode::InHead, tag);
                }
            },
            Mode::AfterHead => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Body => {
                    self.insert(tag.name, tag.attrs);
                    self.frameset_ok = false;
                    self.mode = Mode::InBody;
                }
                Tag::Frameset => {
                    self.insert(tag.name, tag.attrs);
                    self.mode = Mode::InFrameset;
                }
                Tag::Base
                | Tag::Basefont
                | Tag::Bgsound
                | Tag::Link
                | Tag::Meta
                | Tag::Noframes
                | Tag::Script
                | Tag::Style
                | Tag::Template
                | Tag::Title => self.start_late_head_content(tag),
                Tag::Head => {}
                _ => {
                    self.imply(Tag::Body);
                    self.mode = Mode::InBody;
                    self.start(Mode::InBody, tag);
                }
            },
            Mode::InBody => self.start_in_body(tag),
            Mode::InTable => self.start_in_table(tag),
            Mode::InCaption => match kind {
                Tag::Caption
                | Tag::Col
                | Tag::Colgroup
                | Tag::Tbody
                | Tag::Td
                | Tag::Tfoot
                | Tag::Th
                | Tag::Thead
                | Tag::Tr => {
                    if self.end_caption() {
                        self.start(self.mode, tag);
                    }
                }
                _ => self.start_in_body(tag),
            },
            Mode::InColumnGroup => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Col => self.insert_void(tag.name, tag.attrs),
                Tag::Template => self.start_head_content(tag),
                _ => {
                    if self.current() == Tag::Colgroup {
                        self.pop();
                        self.mode = Mode::InTable;
                        self.start(Mode::InTable, tag);
                    }
                }
            },
            Mode::InTableBody => match kind {
                Tag::Tr => {
                    self.clear_to(&[Tag::Tbody, Tag::Tfoot, Tag::Thead]);
                    self.insert(tag.name, tag.attrs);
                    self.mode = Mode::InRow;
                }
                Tag::Th | Tag::Td => {
                    self.clear_to(&[Tag::Tbody, Tag::Tfoot, Tag::Thead]);
                    self.imply(Tag::Tr);
                    self.mode = Mode::InRow;
                    self.start(Mode::InRow, tag);
                }
                Tag::Caption | Tag::Col | Tag::Colgroup | Tag::Tbody | Tag::Tfoot | Tag::Thead => {
                    if self.end_table_section() {
                        self.start(Mode::InTable, tag);
                    }
                }
                _ => self.start_in_table(tag),
            },
            Mode::InRow => match kind {
                Tag::Th | Tag::Td => {
                    self.clear_to(&[Tag::Tr]);
                    self.insert(tag.name, tag.attrs);
                    self.mode = Mode::InCell;
                    self.formatting.push(Formatting::Marker);
                }
                Tag::Caption
                | Tag::Col
                | Tag::Colgroup
                | Tag::Tbody
                | Tag::Tfoot
                | Tag::Thead
                | Tag::Tr => {
                    if self.end_row() {
                        self.start(Mode::InTableBody, tag);
                    }
                }
                _ => self.start_in_table(tag),
            },
            Mode::InCell => match kind {
                Tag::Caption
                | Tag::Col
                | Tag::Colgroup
                | Tag::Tbody
                | Tag::Td
                | Tag::Tfoot
                | Tag::Th
                | Tag::Thead
                | Tag::Tr => {
                    if self.end_cell() {
                        self.start(self.mode, tag);
                    }
                }
                _ => self.start_in_body(tag),
            },
            Mode::InTemplate => {
                let next = match kind {
                    Tag::Base
                    | Tag::Basefont
                    | Tag::Bgsound
                    | Tag::Link
                    | Tag::Meta
                    | Tag::Noframes
                    | Tag::Script
                    | Tag::Style
                    | Tag::Template
                    | Tag::Title => return self.start_head_content(tag),
                    Tag::Caption | Tag::Colgroup | Tag::Tbody | Tag::Tfoot | Tag::Thead => {
                        Mode::InTable
                    }
                    Tag::Col => Mode::InColumnGroup,
                    Tag::Tr => Mode::InTableBody,
                    Tag::Td | Tag::Th => Mode::InRow,
                    _ => Mode::InBody,
                };
                if let Some(mode) = self.template_modes.last_mut() {
                    *mode = next;
                }
                self.mode = next;
                self.start(next, tag);
            }
            Mode::AfterBody | Mode::AfterAfterBody => {
                if kind == Tag::Html {
                    return self.start_in_body(tag);
                }
                self.mode = Mode::InBody;
                self.start_in_body(tag);
            }
            Mode::InFrameset => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Frameset => {
                    self.insert(tag.name, tag.attrs);
                }
                Tag::Frame => self.insert_void(tag.name, tag.attrs),
                Tag::Noframes => self.start_head_content(tag),
                _ => {}
            },
            Mode::AfterFrameset | Mode::AfterAfterFrameset => match kind {
                Tag::Html => self.start_in_body(tag),
                Tag::Noframes => self.start_head_content(tag),
                _ => {}
            },
        }
    }

    // what belongs in the head, wherever it is found
    fn start_head_content(&mut self, tag: StartTag) {
        match tag.name.tag {
            Tag::Template => {
                self.insert(tag.name, tag.attrs);
                self.formatting.push(Formatting::Marker);
                self.frameset_ok = false;
                self.mode = Mode::InTemplate;
                self.template_modes.push(Mode::InTemplate);
            }
            Tag::Title | Tag::Noframes | Tag::Style | Tag::Script => self.insert_raw(tag),
            _ => self.insert_void(tag.name, tag.attrs),
        }
    }

    // it goes into the head though the head was closed
    fn start_late_head_content(&mut self, tag: StartTag) {
        let Some(head) = self.head else {
            return;
        };
        let position = self.stack.len();
        self.push(Open {
            id: head,
            target: head,
            tag: Tag::Head,
            foreign: false,
            html_inside: false,
            text_inside: false,
        });
        self.start_head_content(tag);
        self.take(position);
    }

    fn start_in_body(&mut self, tag: StartTag) {
        let kind = tag.name.tag;
        match kind {
            Tag::Html | Tag::Head | Tag::Body if self.bare => {
                self.insert(tag.name, tag.attrs);
            }
            Tag::Html => {
                if !self.has(Tag::Template) {
                    self.merge_attributes(self.stack[0].id, tag.attrs);
                }
            }
            Tag::Base
            | Tag::Basefont
            | Tag::Bgsound
            | Tag::Link
            | Tag::Meta
            | Tag::Noframes
            | Tag::Script
            | Tag::Style
            | Tag::Template
            | Tag::Title => self.start_head_content(tag),
            Tag::Body => {
                if let Some(body) = self.stack.get(1).copied()
                    && body.tag == Tag::Body
                    && !self.has(Tag::Template)
                {
                    self.frameset_ok = false;
                    self.merge_attributes(body.id, tag.attrs);
                }
            }
            Tag::Frameset => {
                if self.frameset_ok
                    && let Some(body) = self.stack.get(1).copied()
                    && body.tag == Tag::Body
                {
                    self.detach(body.id);
                    self.document.free_tree(body.id);
                    self.truncate(1);
                    self.insert(tag.name, tag.attrs);
                    self.mode = Mode::InFrameset;
                }
            }
            Tag::Address
            | Tag::Article
            | Tag::Aside
            | Tag::Blockquote
            | Tag::Center
            | Tag::Details
            | Tag::Dialog
            | Tag::Dir
            | Tag::Div
            | Tag::Dl
            | Tag::Fieldset
            | Tag::Figcaption
            | Tag::Figure
            | Tag::Footer
            | Tag::Header
            | Tag::Hgroup
            | Tag::Main
            | Tag::Menu
            | Tag::Nav
            | Tag::Ol
            | Tag::P
            | Tag::Search
            | Tag::Section
            | Tag::Summary
            | Tag::Ul => {
                self.close_paragraph();
                self.insert(tag.name, tag.attrs);
            }
            Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6 => {
                self.close_paragraph();
                if is_heading(self.current()) {
                    self.pop();
                }
                self.insert(tag.name, tag.attrs);
            }
            Tag::Pre | Tag::Listing => {
                self.close_paragraph();
                self.insert(tag.name, tag.attrs);
                self.skip_newline = true;
                self.frameset_ok = false;
            }
            Tag::Form => {
                let in_template = self.has(Tag::Template);
                if self.form.is_none() || in_template {
                    self.close_paragraph();
                    let form = self.insert(tag.name, tag.attrs);
                    if !in_template {
                        self.form = Some(form);
                    }
                }
            }
            Tag::Li | Tag::Dd | Tag::Dt => self.start_item(tag),
            Tag::Plaintext => {
                self.close_paragraph();
                self.insert_raw(tag);
            }
            Tag::Button => {
                if self.in_scope(Tag::Button) {
                    self.imply_ends(Tag::Other);
                    self.pop_through(Tag::Button);
                }
                self.reopen_formatting();
                self.insert(tag.name, tag.attrs);
                self.frameset_ok = false;
            }
            Tag::A => {
                if let Some((_, open)) = self.last_formatting(Tag::A) {
                    self.end_formatting(Tag::A);
                    if let Some(entry) = self.formatted(open) {
                        self.formatting.remove(entry);
                    }
                    if let Some(position) = self.position(open) {
                        self.take(position);
                    }
                }
                self.format(tag);
            }
            Tag::B
            | Tag::Big
            | Tag::Code
            | Tag::Em
            | Tag::Font
            | Tag::I
            | Tag::S
            | Tag::Small
            | Tag::Strike
            | Tag::Strong
            | Tag::Tt
            | Tag::U => self.format(tag),
            Tag::Nobr => {
                self.reopen_formatting();
                if self.in_scope(Tag::Nobr) {
                    self.end_formatting(Tag::Nobr);
                }
                self.format(tag);
            }
            Tag::Applet | Tag::Marquee | Tag::Object => {
                self.reopen_formatting();
                self.insert(tag.name, tag.attrs);
                self.formatting.push(Formatting::Marker);
                self.frameset_ok = false;
            }
            Tag::Table => {
                if self.quirks != Quirks::Full {
                    self.close_paragraph();
                }
                self.insert(tag.name, tag.attrs);
                self.frameset_ok = false;
                self.mode = Mode::InTable;
            }
            Tag::Area | Tag::Br | Tag::Embed | Tag::Img | Tag::Keygen | Tag::Wbr => {
                self.reopen_formatting();
                self.insert_void(tag.name, tag.attrs);
                self.frameset_ok = false;
            }
            Tag::Image => self.start_in_body(StartTag {
                name: Name::tagged(Tag::Img),
                ..tag
            }),
            Tag::Input => {
                if self.in_scope(Tag::Select) {
                    self.pop_through(Tag::Select);
                }
                self.reopen_formatting();
                let hidden = is_hidden_input(&tag.attrs);
                self.insert_void(tag.name, tag.attrs);
                self.frameset_ok &= hidden;
            }
            Tag::Param | Tag::Source | Tag::Track => self.insert_void(tag.name, tag.attrs),
            Tag::Hr => {
                self.close_paragraph();
                if self.in_scope(Tag::Select) {
                    self.imply_ends(Tag::Other);
                }
                self.insert_void(tag.name, tag.attrs);
                self.frameset_ok = false;
            }
            Tag::Textarea => {
                self.insert_raw(tag);
                self.skip_newline = true;
                self.frameset_ok = false;
            }
            Tag::Xmp => {
                self.close_paragraph();
                self.reopen_formatting();
                self.frameset_ok = false;
                self.insert_raw(tag);
            }
            Tag::Iframe => {
                self.frameset_ok = false;
                self.insert_raw(tag);
            }
            Tag::Noembed => self.insert_raw(tag),
            Tag::Noscript if self.scripting => self.insert_raw(tag),
            Tag::Select => {
                if self.in_select_context() {
                    return;
                }
                // a select inside a select ends the outer one instead
                if self.in_scope(Tag::Select) {
                    self.pop_through(Tag::Select);
                    return;
                }
                self.reopen_formatting();
                self.insert(tag.name, tag.attrs);
                self.frameset_ok = false;
            }
            Tag::Option | Tag::Optgroup => {
                if self.in_scope(Tag::Select) {
                    let except = match kind {
                        Tag::Option => Tag::Optgroup,
                        _ => Tag::Other,
                    };
                    self.imply_ends(except);
                } else if self.current() == Tag::Option {
                    self.pop();
                }
                self.reopen_formatting();
                self.insert(tag.name, tag.attrs);
            }
            Tag::Rb | Tag::Rtc => {
                if self.in_scope(Tag::Ruby) {
                    self.imply_ends(Tag::Other);
                }
                self.insert(tag.name, tag.attrs);
            }
            Tag::Rp | Tag::Rt => {
                if self.in_scope(Tag::Ruby) {
                    self.imply_ends(Tag::Rtc);
                }
                self.insert(tag.name, tag.attrs);
            }
            Tag::Math => {
                self.reopen_formatting();
                self.insert_foreign(Namespace::MathMl, tag);
            }
            Tag::Svg => {
                self.reopen_formatting();
                self.insert_foreign(Namespace::Svg, tag);
            }
            Tag::Caption
            | Tag::Col
            | Tag::Colgroup
            | Tag::Frame
            | Tag::Head
            | Tag::Tbody
            | Tag::Td
            | Tag::Tfoot
            | Tag::Th
            | Tag::Thead
            | Tag::Tr => {}
            _ => {
                self.reopen_formatting();
                self.insert(tag.name, tag.attrs);
            }
        }
    }

    fn in_select_context(&self) -> bool {
        self.context
            .is_some_and(|context| context.tag == Tag::Select)
    }

    // a list item ends the one before it, unless a list or another block is open in that
    fn start_item(&mut self, tag: StartTag) {
        let ends: &[Tag] = match tag.name.tag {
            Tag::Li => &[Tag::Li],
            _ => &[Tag::Dd, Tag::Dt],
        };
        self.frameset_ok = false;
        if ends.iter().any(|&end| self.has(end)) {
            for index in (0..self.stack.len()).rev() {
                let open = self.stack[index];
                if ends.contains(&open.tag) {
                    self.truncate(index);
                    break;
                }
                if is_special(&open) && !matches!(open.tag, Tag::Address | Tag::Div | Tag::P) {
                    break;
                }
            }
        }
        self.close_paragraph();
        self.insert(tag.name, tag.attrs);
    }

    fn start_in_table(&mut self, tag: StartTag) {
        match tag.name.tag {
            Tag::Caption => {
                self.clear_to(&[Tag::Table]);
                self.formatting.push(Formatting::Marker);
                self.insert(tag.name, tag.attrs);
                self.mode = Mode::InCaption;
            }
            Tag::Colgroup => {
                self.clear_to(&[Tag::Table]);
                self.insert(tag.name, tag.attrs);
                self.mode = Mode::InColumnGroup;
            }
            Tag::Col => {
                self.clear_to(&[Tag::Table]);
                self.imply(Tag::Colgroup);
                self.mode = Mode::InColumnGroup;
                self.start(Mode::InColumnGroup, tag);
            }
            Tag::Tbody | Tag::Tfoot | Tag::Thead => {
                self.clear_to(&[Tag::Table]);
                self.insert(tag.name, tag.attrs);
                self.mode = Mode::InTableBody;
            }
            Tag::Td | Tag::Th | Tag::Tr => {
                self.clear_to(&[Tag::Table]);
                self.imply(Tag::Tbody);
                self.mode = Mode::InTableBody;
                self.start(Mode::InTableBody, tag);
            }
            Tag::Table => {
                if self.in_table_scope(Tag::Table) {
                    self.pop_through(Tag::Table);
                    self.reset_mode();
                    self.start(self.mode, tag);
                }
            }
            Tag::Style | Tag::Script | Tag::Template => self.start_head_content(tag),
            Tag::Input if is_hidden_input(&tag.attrs) => {
                self.insert_void(tag.name, tag.attrs);
            }
            Tag::Form => {
                let in_template = self.has(Tag::Template);
                if self.form.is_none() || in_template {
                    let form = self.insert(tag.name, tag.attrs);
                    self.pop();
                    if !in_template {
                        self.form = Some(form);
                    }
                }
            }
            _ => {
                self.foster = true;
                self.start_in_body(tag);
                self.foster = false;
            }
        }
    }

    // each of these says whether there was one to end

    fn end_caption(&mut self) -> bool {
        if !self.in_table_scope(Tag::Caption) {
            return false;
        }
        self.pop_through(Tag::Caption);
        self.clear_formatting();
        self.mode = Mode::InTable;
        true
    }

    fn end_table_section(&mut self) -> bool {
        let sections = [Tag::Tbody, Tag::Thead, Tag::Tfoot];
        if self.find_in_scope(Scope::Table, &sections).is_none() {
            return false;
        }
        self.clear_to(&sections);
        self.pop();
        self.mode = Mode::InTable;
        true
    }

    fn end_row(&mut self) -> bool {
        if !self.in_table_scope(Tag::Tr) {
            return false;
        }
        self.clear_to(&[Tag::Tr]);
        self.pop();
        self.mode = Mode::InTableBody;
        true
    }

    fn end_cell(&mut self) -> bool {
        let Some(index) = self.find_in_scope(Scope::Table, &[Tag::Td, Tag::Th]) else {
            return false;
        };
        self.truncate(index);
        self.clear_formatting();
        self.mode = Mode::InRow;
        true
    }

    // end tags

    fn end(&mut self, mode: Mode, name: &Name) {
        let kind = name.tag;
        match mode {
            Mode::Initial | Mode::BeforeHtml | Mode::BeforeHead => {
                if matches!(kind, Tag::Head | Tag::Body | Tag::Html | Tag::Br) {
                    // up to an open head, which the tag then ends
                    if mode == Mode::Initial {
                        self.quirks = Quirks::Full;
                    }
                    if mode != Mode::BeforeHead {
                        self.imply(Tag::Html);
                    }
                    self.head = Some(self.imply(Tag::Head));
                    self.mode = Mode::InHead;
                    self.end(Mode::InHead, name);
                } else if mode == Mode::Initial {
                    self.quirks = Quirks::Full;
                    self.mode = Mode::BeforeHtml;
                }
            }
            Mode::InHead => match kind {
                Tag::Head => self.leave_head(),
                Tag::Body | Tag::Html | Tag::Br => {
                    self.leave_head();
                    self.end(Mode::AfterHead, name);
                }
                Tag::Template => self.end_template(),
                _ => {}
            },
            Mode::InHeadNoscript => match kind {
                Tag::Noscript => self.leave_head(),
                Tag::Br => {
                    self.leave_head();
                    self.end(Mode::InHead, name);
                }
                _ => {}
            },
            Mode::AfterHead => match kind {
                Tag::Template => self.end_template(),
                Tag::Body | Tag::Html | Tag::Br => {
                    self.imply(Tag::Body);
                    self.mode = Mode::InBody;
                    self.end_in_body(name);
                }
                _ => {}
            },
            Mode::InBody => self.end_in_body(name),
            Mode::InTable => self.end_in_table(name),
            Mode::InCaption => match kind {
                Tag::Caption => {
                    self.end_caption();
                }
                Tag::Table => {
                    if self.end_caption() {
                        self.end(self.mode, name);
                    }
                }
                Tag::Body
                | Tag::Col
                | Tag::Colgroup
                | Tag::Html
                | Tag::Tbody
                | Tag::Td
                | Tag::Tfoot
                | Tag::Th
                | Tag::Thead
                | Tag::Tr => {}
                _ => self.end_in_body(name),
            },
            Mode::InColumnGroup => match kind {
                Tag::Col => {}
                Tag::Template => self.end_template(),
                _ => {
                    if self.current() == Tag::Colgroup {
                        self.pop();
                        self.mode = Mode::InTable;
                        if kind != Tag::Colgroup {
                            self.end(Mode::InTable, name);
                        }
                    }
                }
            },
            Mode::InTableBody => match kind {
                Tag::Tbody | Tag::Tfoot | Tag::Thead => {
                    if self.in_table_scope(kind) {
                        self.end_table_section();
                    }
                }
                Tag::Table => {
                    if self.end_table_section() {
                        self.end(Mode::InTable, name);
                    }
                }
                Tag::Body
                | Tag::Caption
                | Tag::Col
                | Tag::Colgroup
                | Tag::Html
                | Tag::Td
                | Tag::Th
                | Tag::Tr => {}
                _ => self.end_in_table(name),
            },
            Mode::InRow => match kind {
                Tag::Tr => {
                    self.end_row();
                }
                Tag::Table => {
                    if self.end_row() {
                        self.end(Mode::InTableBody, name);
                    }
                }
                Tag::Tbody | Tag::Tfoot | Tag::Thead => {
                    if self.in_table_scope(kind) && self.end_row() {
                        self.end(Mode::InTableBody, name);
                    }
                }
                Tag::Body
                | Tag::Caption
                | Tag::Col
                | Tag::Colgroup
                | Tag::Html
                | Tag::Td
                | Tag::Th => {}
                _ => self.end_in_table(name),
            },
            Mode::InCell => match kind {
                Tag::Td | Tag::Th => {
                    if self.in_table_scope(kind) {
                        self.pop_through(kind);
                        self.clear_formatting();
                        self.mode = Mode::InRow;
                    }
                }
                Tag::Table | Tag::Tbody | Tag::Tfoot | Tag::Thead | Tag::Tr => {
                    if self.in_table_scope(kind) && self.end_cell() {
                        self.end(self.mode, name);
                    }
                }
                Tag::Body | Tag::Caption | Tag::Col | Tag::Colgroup | Tag::Html => {}
                _ => self.end_in_body(name),
            },
            Mode::InTemplate => {
                if kind == Tag::Template {
                    self.end_template();
                }
            }
            Mode::AfterBody => {
                if kind == Tag::Html {
                    if self.context.is_none() {
                        self.mode = Mode::AfterAfterBody;
                    }
                } else {
                    self.mode = Mode::InBody;
                    self.end_in_body(name);
                }
            }
            Mode::AfterAfterBody => {
                self.mode = Mode::InBody;
                self.end_in_body(name);
            }
            Mode::InFrameset => {
                if kind == Tag::Frameset && self.stack.len() > 1 {
                    self.pop();
                    if self.context.is_none() && self.current() != Tag::Frameset {
                        self.mode = Mode::AfterFrameset;
                    }
                }
            }
            Mode::AfterFrameset => {
                if kind == Tag::Html {
                    self.mode = Mode::AfterAfterFrameset;
                }
            }
            Mode::AfterAfterFrameset => {}
        }
    }

    fn end_template(&mut self) {
        if !self.has(Tag::Template) {
            return;
        }
        self.imply_ends_thoroughly();
        self.pop_through(Tag::Template);
        self.clear_formatting();
        self.template_modes.pop();
        self.reset_mode();
    }

    fn end_in_table(&mut self, name: &Name) {
        match name.tag {
            Tag::Table => {
                if self.in_table_scope(Tag::Table) {
                    self.pop_through(Tag::Table);
                    self.reset_mode();
                }
            }
            Tag::Body
            | Tag::Caption
            | Tag::Col
            | Tag::Colgroup
            | Tag::Html
            | Tag::Tbody
            | Tag::Td
            | Tag::Tfoot
            | Tag::Th
            | Tag::Thead
            | Tag::Tr => {}
            Tag::Template => self.end_template(),
            _ => {
                self.foster = true;
                self.end_in_body(name);
                self.foster = false;
            }
        }
    }

    fn end_in_body(&mut self, name: &Name) {
        let kind = name.tag;
        match kind {
            Tag::Html | Tag::Head | Tag::Body if self.bare => self.end_ordinary(name),
            Tag::Template => self.end_template(),
            Tag::Body | Tag::Html => {
                if self.in_scope(Tag::Body) {
                    self.mode = Mode::AfterBody;
                    if kind == Tag::Html {
                        self.end(Mode::AfterBody, name);
                    }
                }
            }
            Tag::Address
            | Tag::Article
            | Tag::Aside
            | Tag::Blockquote
            | Tag::Button
            | Tag::Center
            | Tag::Details
            | Tag::Dialog
            | Tag::Dir
            | Tag::Div
            | Tag::Dl
            | Tag::Fieldset
            | Tag::Figcaption
            | Tag::Figure
            | Tag::Footer
            | Tag::Header
            | Tag::Hgroup
            | Tag::Listing
            | Tag::Main
            | Tag::Menu
            | Tag::Nav
            | Tag::Ol
            | Tag::Pre
            | Tag::Search
            | Tag::Section
            | Tag::Select
            | Tag::Summary
            | Tag::Ul
            | Tag::Dd
            | Tag::Dt => self.end_in_scope(Scope::Default, &[kind]),
            Tag::Li => self.end_in_scope(Scope::ListItem, &[kind]),
            Tag::H1 | Tag::H2 | Tag::H3 | Tag::H4 | Tag::H5 | Tag::H6 => self.end_in_scope(
                Scope::Default,
                &[Tag::H1, Tag::H2, Tag::H3, Tag::H4, Tag::H5, Tag::H6],
            ),
            Tag::Form => self.end_form(),
            Tag::P => {
                // an end tag with no paragraph open stands for an empty one
                if self.find_in_scope(Scope::Button, &[Tag::P]).is_none() {
                    self.imply(Tag::P);
                }
                self.close_paragraph();
            }
            Tag::A
            | Tag::B
            | Tag::Big
            | Tag::Code
            | Tag::Em
            | Tag::Font
            | Tag::I
            | Tag::Nobr
            | Tag::S
            | Tag::Small
            | Tag::Strike
            | Tag::Strong
            | Tag::Tt
            | Tag::U => self.end_formatting(kind),
            Tag::Applet | Tag::Marquee | Tag::Object => {
                if self.in_scope(kind) {
                    self.pop_through(kind);
                    self.clear_formatting();
                }
            }
            Tag::Br => {
                self.reopen_formatting();
                self.insert_void(Name::tagged(Tag::Br), Attributes::new());
                self.frameset_ok = false;
            }
            _ => self.end_ordinary(name),
        }
    }

    fn end_in_scope(&mut self, scope: Scope, tags: &[Tag]) {
        if let Some(index) = self.find_in_scope(scope, tags) {
            self.truncate(index);
        }
    }

    fn end_form(&mut self) {
        if self.has(Tag::Template) {
            return self.end_in_scope(Scope::Default, &[Tag::Form]);
        }
        let Some(position) = self.form.take().and_then(|form| self.position(form)) else {
            return;
        };
        if self.stack[position + 1..]
            .iter()
            .any(|open| bounds(Scope::Default, open))
        {
            return;
        }
        // what is still open inside the form stays open without it
        self.imply_ends(Tag::Other);
        self.take(position);
    }

    fn end_ordinary(&mut self, name: &Name) {
        if name.tag != Tag::Other && !self.has(name.tag) {
            return;
        }
        for index in (0..self.stack.len()).rev() {
            let open = self.stack[index];
            let same = open.tag == name.tag
                && !open.foreign
                && (open.tag != Tag::Other
                    || self
                        .document
                        .element(open.id)
                        .is_some_and(|element| element.name == name.as_str()));
            if same {
                // the root of bare markup and fragments is no element
                if index > 0 || !self.bare && self.context.is_none() {
                    self.truncate(index);
                }
                return;
            }
            if is_special(&open) {
                return;
            }
        }
    }
}

fn is_hidden_input(attrs: &Attributes) -> bool {
    attrs
        .get("type")
        .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"))
}
