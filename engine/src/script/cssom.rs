// the CSS object model pages and CSS-in-JS libraries write through: a style element's sheet,
// document.styleSheets, CSSStyleSheet with insertRule, deleteRule and replace, the rules a
// sheet lists, and constructed sheets adopted by a document or a shadow root

use super::declarations::DeclarationBlock;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use rules::{Context, Parts, RuleKind, media_queries, rule_prelude, split_rules};
use std::cell::{Cell, OnceCell};

pub(super) mod rules;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CssomMember {
    SheetConstructor,
    RuleConstructor,
    CssRules,
    InsertRule,
    DeleteRule,
    AddRule,
    RemoveRule,
    Replace,
    ReplaceSync,
    OwnerNode,
    Disabled,
    SetDisabled,
    Media,
    Href,
    Title,
    Type,
    Nothing,
    RuleText,
    RuleType,
    RuleSelector,
    SetSelector,
    RuleStyle,
    SetStyle,
    RuleSheet,
    ParentRule,
    Ignore,
    GroupRules,
    ConditionText,
    RuleName,
    SetName,
    LayerNames,
    ScopeStart,
    ScopeEnd,
    Count,
    AppendRule,
    DeleteKeyframe,
    FindRule,
    KeyText,
    SetKeyText,
    SetMedia,
    Item,
    MediaText,
    SetMediaText,
    AppendMedium,
    DeleteMedium,
}

// a CSSRuleList script holds, and the rules it was last made to show
struct RuleList {
    object: ObjectHandle,
    array: ArrayHandle,
    rules: Vec<(Rc<RuleState>, Value)>,
}

impl RuleList {
    fn show(&self) {
        let values: Vec<Value> = self.rules.iter().map(|(_, rule)| rule.clone()).collect();
        self.array.borrow_mut().values = values.into();
    }

    fn position(&self, rule: &Rc<RuleState>) -> Option<usize> {
        (self.rules.iter()).position(|(held, _)| Rc::ptr_eq(held, rule))
    }

    fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.mark_object(self.object.clone());
        for (_, rule) in &self.rules {
            tracer.trace_value(rule);
        }
    }
}

pub(super) struct AdoptedSheets {
    target: ArrayHandle,
    proxy: Option<object::ObjectWeak>,
}

impl Default for AdoptedSheets {
    fn default() -> Self {
        Self {
            target: heap::alloc_array(Vec::new().into()),
            proxy: None,
        }
    }
}

impl AdoptedSheets {
    pub(super) fn proxy(&self) -> Option<ObjectHandle> {
        self.proxy.as_ref()?.upgrade()
    }

    fn unsubscribe(&self, root: NodeId) {
        for sheet in self
            .target
            .borrow()
            .values
            .as_slice()
            .iter()
            .filter_map(ScriptRuntime::sheet_state)
        {
            sheet.adopters.borrow_mut().remove(&root);
        }
    }
}

pub(super) struct SheetState {
    // the style element the sheet belongs to; a constructed sheet has none
    owner: Option<NodeId>,
    document: NodeId,
    adopters: RefCell<HashSet<NodeId>>,
    // a constructed sheet's rules, and its own disabled flag
    rules: RefCell<Vec<String>>,
    disabled: Cell<bool>,
    media: RefCell<String>,
    // what those who adopted it read, which are often many, until one of these changes
    text: RefCell<Option<Rc<str>>>,
    media_list: OnceCell<ObjectHandle>,
    // what cssRules answers with, once read
    list: RefCell<Option<RuleList>>,
}

impl SheetState {
    fn adopted_text(&self) -> Rc<str> {
        let make = || {
            let text = self.rules.borrow().join("\n");
            match &**self.media.borrow() {
                "" => text.into(),
                media => format!("@media {media} {{ {text} }}").into(),
            }
        };
        (self.text.borrow_mut()).get_or_insert_with(make).clone()
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Some(list) = &*self.list.borrow() {
            list.trace(tracer);
        }
        if let Some(media) = self.media_list.get() {
            tracer.mark_object(media.clone());
        }
    }
}

pub(super) struct RuleState {
    kind: &'static RuleKind,
    context: Context,
    // the text the cascade reads, which stays as written until script edits the rule
    source: RefCell<String>,
    parts: OnceCell<RefCell<Parts>>,
    block: OnceCell<RefCell<DeclarationBlock>>,
    list: RefCell<Option<RuleList>>,
    style: OnceCell<ElementHandle>,
    media_list: OnceCell<ObjectHandle>,
    // the rule or the sheet that lists this one, each null once it is taken out
    parent: RefCell<Value>,
    sheet: RefCell<Value>,
}

impl RuleState {
    fn parts(&self) -> &RefCell<Parts> {
        self.parts.get_or_init(|| {
            let parts = Parts::parse(&self.source.borrow(), self.kind, self.context);
            RefCell::new(parts)
        })
    }

    pub(super) fn block(&self) -> &RefCell<DeclarationBlock> {
        (self.block).get_or_init(|| RefCell::new(self.kind.block(&self.parts().borrow().own)))
    }

    pub(super) fn set_text(&self, text: &str) {
        self.block().replace(self.kind.block(text));
    }

    fn inner(&self) -> Option<Context> {
        self.kind.inner(self.context)
    }

    fn text(&self) -> String {
        if self.inner().is_none() && !self.kind.styles() {
            return self.source.borrow().trim().to_string();
        }
        self.parts().borrow().text(self.kind, self.context)
    }

    fn prelude(&self) -> String {
        rule_prelude(&self.parts().borrow().header)
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        tracer.trace_value(&self.parent.borrow());
        tracer.trace_value(&self.sheet.borrow());
        if let Some(list) = &*self.list.borrow() {
            list.trace(tracer);
        }
        if let Some(media) = self.media_list.get() {
            tracer.mark_object(media.clone());
        }
    }
}

pub(super) struct CssomInterfaces {
    pub(super) sheet: ObjectHandle,
    rules: Vec<(&'static str, ObjectHandle)>,
    rule: ObjectHandle,
    rule_list: ObjectHandle,
    sheet_list: ObjectHandle,
    media_list: ObjectHandle,
}

fn native(member: CssomMember) -> Native {
    Native::Cssom(member)
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> CssomInterfaces {
    use CssomMember as M;
    let plain = |prototype: &ObjectHandle| {
        new_object(JsObject::with_prototype(
            Some(prototype.clone()),
            ObjectClass::Ordinary,
        ))
    };
    let accessor = |target: &ObjectHandle, name: &str, get: M, set: Option<M>| {
        let get = build.function(native(get), &format!("get {name}"), 0);
        let set =
            set.map(|set| Value::Object(build.function(native(set), &format!("set {name}"), 1)));
        target.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(get)), set),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    };
    let method = |target: &ObjectHandle, name: &str, member: M, length: u32| {
        let function = build.function(native(member), name, length);
        target.borrow_mut().define(
            name.to_string(),
            Property {
                enumerable: true,
                ..Property::data(Value::Object(function))
            },
        );
    };
    let tag = |target: &ObjectHandle, name: &str| {
        target.borrow_mut().define(
            symbol_key!(toStringTag).to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(name.into()))
            },
        );
    };
    let style_sheet = plain(object_prototype);
    for (name, member, setter) in [
        ("ownerNode", M::OwnerNode, None),
        ("disabled", M::Disabled, Some(M::SetDisabled)),
        ("media", M::Media, Some(M::SetMedia)),
        ("href", M::Href, None),
        ("title", M::Title, None),
        ("type", M::Type, None),
        ("parentStyleSheet", M::Nothing, None),
    ] {
        accessor(&style_sheet, name, member, setter);
    }
    tag(&style_sheet, "StyleSheet");
    let illegal = build.constructor(native(M::RuleConstructor), "StyleSheet", 0, &style_sheet);
    globals.push(("StyleSheet", Value::Object(illegal)));
    let sheet = plain(&style_sheet);
    accessor(&sheet, "cssRules", M::CssRules, None);
    accessor(&sheet, "rules", M::CssRules, None);
    accessor(&sheet, "ownerRule", M::Nothing, None);
    for (name, member, length) in [
        ("insertRule", M::InsertRule, 1),
        ("deleteRule", M::DeleteRule, 1),
        ("addRule", M::AddRule, 0),
        ("removeRule", M::RemoveRule, 0),
        ("replace", M::Replace, 1),
        ("replaceSync", M::ReplaceSync, 1),
    ] {
        method(&sheet, name, member, length);
    }
    tag(&sheet, "CSSStyleSheet");
    let constructor = build.constructor(native(M::SheetConstructor), "CSSStyleSheet", 0, &sheet);
    globals.push(("CSSStyleSheet", Value::Object(constructor)));
    let rule = plain(object_prototype);
    accessor(&rule, "cssText", M::RuleText, Some(M::Ignore));
    accessor(&rule, "type", M::RuleType, None);
    accessor(&rule, "parentStyleSheet", M::RuleSheet, None);
    accessor(&rule, "parentRule", M::ParentRule, None);
    tag(&rule, "CSSRule");
    let rule_constructor = build.constructor(native(M::RuleConstructor), "CSSRule", 0, &rule);
    for (name, value) in [
        ("STYLE_RULE", 1.0),
        ("CHARSET_RULE", 2.0),
        ("IMPORT_RULE", 3.0),
        ("MEDIA_RULE", 4.0),
        ("FONT_FACE_RULE", 5.0),
        ("PAGE_RULE", 6.0),
        ("KEYFRAMES_RULE", 7.0),
        ("KEYFRAME_RULE", 8.0),
        ("NAMESPACE_RULE", 10.0),
        ("SUPPORTS_RULE", 12.0),
    ] {
        for target in [&rule_constructor, &rule] {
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
    globals.push(("CSSRule", Value::Object(rule_constructor)));
    let grouping = plain(&rule);
    let holds_rules = |target: &ObjectHandle| {
        accessor(target, "cssRules", M::GroupRules, None);
        method(target, "insertRule", M::InsertRule, 1);
        method(target, "deleteRule", M::DeleteRule, 1);
    };
    holds_rules(&grouping);
    let condition = plain(&grouping);
    accessor(&condition, "conditionText", M::ConditionText, None);
    let mut expose = |name: &'static str, prototype: &ObjectHandle| {
        tag(prototype, name);
        let constructor = build.constructor(native(M::RuleConstructor), name, 0, prototype);
        globals.push((name, Value::Object(constructor)));
    };
    expose("CSSRule", &rule);
    expose("CSSGroupingRule", &grouping);
    expose("CSSConditionRule", &condition);
    let mut rules = Vec::new();
    for interface in rules::interfaces() {
        let prototype = plain(match interface {
            "CSSMediaRule" | "CSSSupportsRule" | "CSSContainerRule" => &condition,
            "CSSLayerBlockRule" | "CSSScopeRule" | "CSSStartingStyleRule" => &grouping,
            _ => &rule,
        });
        let selector = ("selectorText", M::RuleSelector, Some(M::SetSelector));
        let style = ("style", M::RuleStyle, Some(M::SetStyle));
        let members: &[(&str, M, Option<M>)] = match interface {
            "CSSStyleRule" | "CSSPageRule" => &[selector, style],
            "CSSFontFaceRule" | "CSSNestedDeclarations" => &[style],
            "CSSKeyframeRule" => &[("keyText", M::KeyText, Some(M::SetKeyText)), style],
            "CSSMediaRule" => &[("media", M::Media, Some(M::SetMedia))],
            "CSSLayerBlockRule"
            | "CSSPropertyRule"
            | "CSSCounterStyleRule"
            | "CSSFontPaletteValuesRule"
            | "CSSFunctionRule" => &[("name", M::RuleName, None)],
            "CSSPositionTryRule" => &[("name", M::RuleName, None), style],
            "CSSScopeRule" => &[("start", M::ScopeStart, None), ("end", M::ScopeEnd, None)],
            "CSSKeyframesRule" => &[
                ("name", M::RuleName, Some(M::SetName)),
                ("cssRules", M::GroupRules, None),
                ("length", M::Count, None),
            ],
            "CSSLayerStatementRule" => &[("nameList", M::LayerNames, None)],
            _ => &[],
        };
        for &(name, member, setter) in members {
            accessor(&prototype, name, member, setter);
        }
        if interface == "CSSStyleRule" {
            holds_rules(&prototype);
        }
        if interface == "CSSKeyframesRule" {
            method(&prototype, "appendRule", M::AppendRule, 1);
            method(&prototype, "deleteRule", M::DeleteKeyframe, 1);
            method(&prototype, "findRule", M::FindRule, 1);
            build.method(&prototype, symbol_key!(iterator), Native::ArrayValues, 0);
        }
        expose(interface, &prototype);
        rules.push((interface, prototype));
    }
    let mut list = |name: &'static str| {
        let prototype = plain(object_prototype);
        accessor(&prototype, "length", M::Count, None);
        method(&prototype, "item", M::Item, 1);
        build.method(&prototype, symbol_key!(iterator), Native::ArrayValues, 0);
        expose(name, &prototype);
        prototype
    };
    let rule_list = list("CSSRuleList");
    let sheet_list = list("StyleSheetList");
    let media_list = list("MediaList");
    accessor(
        &media_list,
        "mediaText",
        M::MediaText,
        Some(M::SetMediaText),
    );
    method(&media_list, "appendMedium", M::AppendMedium, 1);
    method(&media_list, "deleteMedium", M::DeleteMedium, 1);
    method(&media_list, "toString", M::MediaText, 0);
    CssomInterfaces {
        sheet,
        rules,
        rule,
        rule_list,
        sheet_list,
        media_list,
    }
}

impl ScriptRuntime {
    fn sheet_state(value: &Value) -> Option<Rc<SheetState>> {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Sheet(state) => Some(state.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    fn new_sheet(&self, owner: Option<NodeId>, prototype: ObjectHandle) -> ObjectHandle {
        new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Sheet(Rc::new(SheetState {
                owner,
                document: self.active_root(),
                adopters: RefCell::default(),
                rules: RefCell::new(Vec::new()),
                text: RefCell::default(),
                disabled: Cell::new(false),
                media: RefCell::new(String::new()),
                media_list: OnceCell::new(),
                list: RefCell::new(None),
            })),
        ))
    }

    // whether the node is a style element or a stylesheet link in a document or shadow tree
    pub(super) fn owns_style_sheet(&self, node: NodeId) -> bool {
        let document = self.document.borrow();
        let root = document.tree_root(node);
        document.element(node).is_some_and(|element| {
            element.name == "style"
                || (element.name == "link"
                    && element.attr("href").is_some()
                    && element.attr("rel").is_some_and(|rel| {
                        rel.split_ascii_whitespace()
                            .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                    }))
        }) && (matches!(document.kind(root), Some(crate::dom::NodeKind::Document))
            || document.shadow_host(root).is_some())
    }

    // whether the node is a link whose stylesheet comes from another origin, whose rules a
    // page may not read; a link that asks with crossorigin only loads what its server lets the
    // page read, and so does the app's own files origin
    fn loads_across_origins(&self, node: NodeId) -> bool {
        self.asks_across_origins(node)
            || self.document.borrow().cssom_rules(node).is_none()
                && self
                    .loaded_sheet(node, |sheet| sheet.closed)
                    .unwrap_or(false)
    }

    // reads what the sheet of a link loaded as
    fn loaded_sheet<T>(
        &self,
        node: NodeId,
        read: impl FnOnce(&crate::navigation::SheetText) -> T,
    ) -> Option<T> {
        self.refresh_stylesheet();
        let document = self.document.borrow();
        let href = document.attribute(node, "href")?;
        let asks = cors::ElementLoad::of(&document, node);
        let inputs = self.layout_inputs.as_ref()?.borrow();
        let (_, sheet) = inputs
            .sheets
            .iter()
            .find(|((_, source, _, _, asked, _), _)| {
                *asked == asks
                    && matches!(source, crate::dom::StylesheetSource::External(reference)
                    if reference == href)
            })?;
        Some(read(sheet))
    }

    fn asks_across_origins(&self, node: NodeId) -> bool {
        let document = self.document.borrow();
        let Some(element) = document.element(node).filter(|el| el.name == "link") else {
            return false;
        };
        let Some(href) = element.attr("href").map(str::trim) else {
            return false;
        };
        if href
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            return false;
        }
        let Some(url) = self.resolve_document_url(href) else {
            return false;
        };
        let origin = url.origin();
        origin != self.location.borrow().origin()
            && !(cors::ElementLoad::of(&document, node).reads_across_origins()
                && (self.web_mode || origin == crate::navigation::FILES_ORIGIN))
    }

    // the sheet of a style element or stylesheet link, the same object each time
    pub(super) fn style_sheet_of(&mut self, node: NodeId) -> Value {
        if !self.owns_style_sheet(node) {
            return Value::Null;
        }
        if let Some(inputs) = &self.layout_inputs
            && let Some(parser) = &inputs.borrow().unparsed_sheets
            && let Some(href) = self.document.borrow().attribute(node, "href")
            && parser.pending_link(node, href)
        {
            return Value::Null;
        }
        if let Some(sheet) = self.sheet_objects.borrow().get(&node) {
            return Value::Object(sheet.clone());
        }
        let prototype = self.intrinsics.cssom.sheet.clone();
        let sheet = self.new_sheet(Some(node), prototype);
        self.sheet_objects.borrow_mut().insert(node, sheet.clone());
        Value::Object(sheet)
    }

    // the sheets of the style elements and stylesheet links in a document or shadow root, in
    // tree order
    pub(super) fn style_sheets_of(&mut self, root: NodeId) -> Value {
        let nodes: Vec<NodeId> = {
            let document = self.document.borrow();
            document
                .descendants(root)
                .filter(|&node| {
                    document
                        .element(node)
                        .is_some_and(|element| matches!(element.name.as_str(), "style" | "link"))
                })
                .collect()
        };
        let sheets = nodes
            .into_iter()
            .map(|node| self.style_sheet_of(node))
            .filter(|sheet| !matches!(sheet, Value::Null))
            .collect();
        let (list, _) = self.new_list(&self.intrinsics.cssom.sheet_list, sheets);
        Value::Object(list)
    }

    fn sheet_rule_list(&self, state: &SheetState) -> Vec<String> {
        self.with_sheet_rules(state, <[String]>::to_vec)
    }

    fn with_sheet_rules<T>(&self, state: &SheetState, read: impl FnOnce(&[String]) -> T) -> T {
        match state.owner {
            Some(node) => {
                if let Some(rules) = self.document.borrow().cssom_rules(node) {
                    return read(rules);
                }
                {
                    let document = self.document.borrow();
                    if document.element(node).is_none_or(|el| el.name != "link") {
                        return read(&split_rules(&document.text_content(node)));
                    }
                }
                let rules = self.loaded_sheet(node, |sheet| split_rules(sheet.rules()));
                read(&rules.unwrap_or_default())
            }
            None => read(&state.rules.borrow()),
        }
    }

    fn store_rules(&self, state: &SheetState, sheet: &Value, rules: Vec<String>) {
        match state.owner {
            Some(node) => self.document.borrow_mut().set_cssom_rules(node, rules),
            None => {
                *state.rules.borrow_mut() = rules;
                state.text.take();
                self.refresh_adopters(state);
            }
        }
        self.refresh_read_rules(state, sheet);
    }

    // a list script holds shows the rules as they are now
    fn refresh_read_rules(&self, state: &SheetState, sheet: &Value) {
        let read = state.list.borrow().is_some();
        if read {
            self.rule_list(state, sheet);
        }
    }

    // writes the text of the sheets a root adopted for the cascade to read
    fn refresh_adopted(&self, root: NodeId) {
        let texts = self.adopted_texts(root);
        self.document.borrow_mut().set_adopted_sheets(root, texts);
    }

    pub(super) fn adopted_texts(&self, root: NodeId) -> Vec<Rc<str>> {
        let Some(list) = self.adopted_sheets.get(&root) else {
            return Vec::new();
        };
        list.target
            .borrow()
            .values
            .as_slice()
            .iter()
            .filter_map(Self::sheet_state)
            .filter(|state| !state.disabled.get())
            .map(|state| state.adopted_text())
            .collect()
    }

    pub(super) fn adopted_sheets_value(&mut self, root: NodeId) -> Value {
        use super::reflect::{ProxyData, ReflectMethod as M};
        let list = self.adopted_sheets.entry(root).or_default();
        if let Some(proxy) = list.proxy() {
            return Value::Object(proxy);
        }
        let target = Value::Array(list.target.clone());
        let mut handler = JsObject::with_prototype(None, ObjectClass::Ordinary);
        handler.insert("owner".into(), self.node_value(root));
        for (name, method, arity) in [
            ("set", M::Set, 4),
            ("deleteProperty", M::DeleteProperty, 2),
            ("defineProperty", M::DefineProperty, 3),
            ("preventExtensions", M::PreventExtensions, 0),
        ] {
            handler.insert(
                name.to_string(),
                self.native_function(Native::AdoptedSheets(root, method), name, arity),
            );
        }
        self.has_proxies = true;
        let proxy = Rc::new(ProxyData {
            target: RefCell::new(Some(target)),
            handler: RefCell::new(Some(Value::Object(new_object(handler)))),
            callable: false,
            constructor: false,
            stand_in: false,
            styles_of: None,
        });
        let proxy = new_object(JsObject::with_prototype(None, ObjectClass::Proxy(proxy)));
        self.adopted_sheets.get_mut(&root).unwrap().proxy = Some(proxy.downgrade());
        Value::Object(proxy)
    }

    pub(super) fn forget_adopted(&mut self, gone: &HashSet<NodeId>) {
        self.adopted_sheets.retain(|root, list| {
            if gone.contains(root) {
                list.unsubscribe(*root);
                return false;
            }
            true
        });
    }

    pub(super) fn trace_adopted(
        &self,
        tracer: &mut heap::Tracer,
        trees: &mut HashMap<NodeId, bool>,
    ) {
        for (&root, list) in &self.adopted_sheets {
            tracer.mark_array(list.target.clone());
            if let Some(proxy) = list.proxy()
                && !tracer.defers_node(root)
                && self.tree_held(root, trees)
            {
                tracer.mark_object(proxy);
            }
        }
    }

    fn adoption_document(&self, root: NodeId) -> NodeId {
        let document = self.document.borrow();
        let top = document.shadow_including_root(root);
        if matches!(document.kind(top), Some(NodeKind::Document)) {
            top
        } else {
            self.active_root()
        }
    }

    fn replace_adopted(&mut self, root: NodeId, sheets: Vec<Value>) {
        let list = self.adopted_sheets.entry(root).or_default();
        list.unsubscribe(root);
        for sheet in sheets.iter().filter_map(Self::sheet_state) {
            sheet.adopters.borrow_mut().insert(root);
        }
        list.target.borrow_mut().values = sheets.into();
        self.refresh_adopted(root);
    }

    fn check_adopted(&mut self, document: NodeId, sheet: &Value) -> Result<(), ScriptError> {
        let Some(state) = Self::sheet_state(sheet) else {
            return Err(self.type_error("The value is not a CSSStyleSheet"));
        };
        if state.owner.is_some() || state.document != document {
            return self.css_error(
                "NotAllowedError",
                "Only stylesheets constructed in this document can be adopted",
            );
        }
        Ok(())
    }

    pub(super) fn set_adopted_sheets(
        &mut self,
        root: NodeId,
        value: Value,
    ) -> Result<(), ScriptError> {
        let mut sheets = self.iterate_to_vec(value)?;
        // web idl converts the sequence before adopting its entries in order
        if sheets
            .iter()
            .any(|sheet| Self::sheet_state(sheet).is_none())
        {
            return Err(self.type_error("The value is not a CSSStyleSheet"));
        }
        let document = self.adoption_document(root);
        for (i, sheet) in sheets.iter().enumerate() {
            if let Err(error) = self.check_adopted(document, sheet) {
                sheets.truncate(i);
                self.replace_adopted(root, sheets);
                return Err(error);
            }
        }
        self.replace_adopted(root, sheets);
        Ok(())
    }

    pub(super) fn edit_adopted_sheets(
        &mut self,
        root: NodeId,
        method: super::reflect::ReflectMethod,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use super::reflect::ReflectMethod as M;
        if matches!(method, M::PreventExtensions) {
            return Ok(Value::Bool(false));
        }
        let key = self.coerce_key(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
        let index = object::array_index(&key).map(|i| i as usize);
        let length = key == "length";
        if !length && index.is_none() {
            return self.call_reflect(method, arguments, None);
        }
        let mut value = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        if matches!(method, M::DefineProperty) {
            let (property, present) = self.descriptor_from(&value)?;
            let Slot::Data(data) = property.slot else {
                return Ok(Value::Bool(false));
            };
            if (present[0] && property.enumerable == length)
                || (present[1] && property.configurable == length)
                || (present[3] && !property.writable)
            {
                return Ok(Value::Bool(false));
            }
            if !present[2] {
                return Ok(Value::Bool(true));
            }
            value = data;
        }
        let delete = matches!(method, M::DeleteProperty);
        if length && delete {
            return Ok(Value::Bool(false));
        }
        let len = if length {
            self.parse_array_length(value.clone())? as usize
        } else {
            0
        };
        let Some(list) = self.adopted_sheets.get(&root) else {
            return Ok(Value::Bool(false));
        };
        let mut sheets = list.target.borrow().values.as_slice().to_vec();
        match index {
            None if len > sheets.len() => return Ok(Value::Bool(false)),
            None if len == sheets.len() => return Ok(Value::Bool(true)),
            None => sheets.truncate(len),
            Some(i) if delete => {
                if i + 1 != sheets.len() {
                    return Ok(Value::Bool(false));
                }
                sheets.pop();
            }
            Some(i) if i > sheets.len() => return Ok(Value::Bool(false)),
            Some(i) => {
                self.check_adopted(self.adoption_document(root), &value)?;
                if i == sheets.len() {
                    sheets.push(value);
                } else {
                    sheets[i] = value;
                }
            }
        }
        self.replace_adopted(root, sheets);
        Ok(Value::Bool(true))
    }

    // a list object of the interface, with the array behind it
    fn new_list(
        &self,
        prototype: &ObjectHandle,
        values: Vec<Value>,
    ) -> (ObjectHandle, ArrayHandle) {
        let array = super::heap::alloc_array(values.into());
        let object = new_object(JsObject::with_prototype(
            Some(prototype.clone()),
            ObjectClass::RuleList(array.clone()),
        ));
        (object, array)
    }

    fn new_rule_list(&self, rules: Vec<(Rc<RuleState>, Value)>) -> RuleList {
        let (object, array) = self.new_list(&self.intrinsics.cssom.rule_list, Vec::new());
        let list = RuleList {
            object,
            array,
            rules,
        };
        list.show();
        list
    }

    // the sheet's list of rules, the same list and the same rules however often it is read
    fn rule_list(&self, state: &SheetState, sheet: &Value) -> Value {
        let mut kept = state.list.borrow_mut();
        let list = kept.get_or_insert_with(|| self.new_rule_list(Vec::new()));
        let rules = &mut list.rules;
        let changed = self.with_sheet_rules(state, |sources| {
            let same = |(rule, source): &(&(Rc<RuleState>, Value), &String)| {
                *rule.0.source.borrow() == **source
            };
            let before = rules.iter().zip(sources).take_while(same).count();
            if before == rules.len() && before == sources.len() {
                return false;
            }
            let after = (rules[before..].iter().rev())
                .zip(sources[before..].iter().rev())
                .take_while(same)
                .count();
            let added: Vec<_> = sources[before..sources.len() - after]
                .iter()
                .map(|source| self.rule_value(source, Context::Top, sheet, &Value::Null))
                .collect();
            let end = rules.len() - after;
            for (rule, _) in rules.splice(before..end, added) {
                *rule.sheet.borrow_mut() = Value::Null;
            }
            true
        });
        if changed {
            list.show();
        }
        Value::Object(list.object.clone())
    }

    fn rule_value(
        &self,
        text: &str,
        context: Context,
        sheet: &Value,
        parent: &Value,
    ) -> (Rc<RuleState>, Value) {
        let kind = RuleKind::of(text, context);
        let interfaces = &self.intrinsics.cssom;
        let prototype = (interfaces.rules.iter())
            .find(|(each, _)| *each == kind.interface)
            .map_or(&interfaces.rule, |(_, prototype)| prototype);
        let rule = Rc::new(RuleState {
            kind,
            context,
            source: RefCell::new(text.to_string()),
            parts: OnceCell::new(),
            block: OnceCell::new(),
            list: RefCell::new(None),
            style: OnceCell::new(),
            media_list: OnceCell::new(),
            parent: RefCell::new(parent.clone()),
            sheet: RefCell::new(sheet.clone()),
        });
        let object = new_object(JsObject::with_prototype(
            Some(prototype.clone()),
            ObjectClass::CssRule(rule.clone()),
        ));
        (rule, Value::Object(object))
    }

    pub(super) fn css_rule(object: &ObjectHandle) -> Option<Rc<RuleState>> {
        match &object.borrow().class {
            ObjectClass::CssRule(rule) => Some(rule.clone()),
            _ => None,
        }
    }

    // makes the list of the rules inside a rule, which a later read or edit finds in place
    fn list_children(&self, rule: &RuleState, object: &ObjectHandle) {
        if rule.list.borrow().is_some() {
            return;
        }
        let context = rule.inner().unwrap_or(Context::Top);
        let parent = Value::Object(object.clone());
        let children = (rule.parts().borrow().children.iter())
            .map(|source| self.rule_value(source, context, &Value::Null, &parent))
            .collect();
        *rule.list.borrow_mut() = Some(self.new_rule_list(children));
    }

    // what an index reads from a keyframes rule or a list of media queries
    pub(super) fn css_index(&self, object: &ObjectHandle, key: &str) -> Option<Value> {
        let index = super::object::array_index(key)? as usize;
        match &object.borrow().class {
            ObjectClass::MediaList(owner) => (media_queries(&self.media_text_of(owner)))
                .into_iter()
                .nth(index)
                .map(|query| Value::String(query.into())),
            ObjectClass::CssRule(rule) if rule.kind.interface == "CSSKeyframesRule" => {
                self.list_children(rule, object);
                let list = rule.list.borrow();
                let (_, child) = list.as_ref()?.rules.get(index)?;
                Some(child.clone())
            }
            _ => None,
        }
    }

    pub(super) fn rule_style_changed(&self, rule: &Rc<RuleState>) {
        rule.parts().borrow_mut().own = rule.block().borrow().text();
        self.rule_changed(rule);
    }

    // writes an edited rule into the rules around it and the sheet, for the cascade to read
    fn rule_changed(&self, rule: &Rc<RuleState>) {
        let parent_of = |rule: &RuleState| match &*rule.parent.borrow() {
            Value::Object(parent) => Self::css_rule(parent),
            _ => None,
        };
        let mut top = rule.clone();
        while let Some(parent) = parent_of(&top) {
            top = parent;
        }
        let sheet = top.sheet.borrow().clone();
        let state = Self::sheet_state(&sheet);
        // a sheet whose text was replaced lets go of its old rules here
        if let Some(state) = &state {
            self.rule_list(state, &sheet);
        }
        let mut current = rule.clone();
        loop {
            let source = current.parts().borrow().source(current.kind);
            *current.source.borrow_mut() = source.clone();
            let Some(parent) = parent_of(&current) else {
                break;
            };
            let at = (parent.list.borrow().as_ref()).and_then(|list| list.position(&current));
            if let Some(at) = at {
                parent.parts().borrow_mut().children[at] = source;
            }
            current = parent;
        }
        let Some(state) = state else {
            return;
        };
        let at = (state.list.borrow().as_ref()).and_then(|list| list.position(&top));
        if let Some(at) = at {
            let mut rules = self.sheet_rule_list(&state);
            rules[at] = top.source.borrow().clone();
            self.store_rules(&state, &sheet, rules);
        }
    }

    fn insert_child(
        &self,
        rule: &Rc<RuleState>,
        object: &ObjectHandle,
        source: String,
        index: usize,
    ) {
        self.list_children(rule, object);
        let context = rule.inner().unwrap_or(Context::Top);
        let parent = Value::Object(object.clone());
        let child = self.rule_value(&source, context, &Value::Null, &parent);
        if let Some(list) = &mut *rule.list.borrow_mut() {
            list.rules.insert(index, child);
            list.show();
        }
        rule.parts().borrow_mut().children.insert(index, source);
        self.rule_changed(rule);
    }

    fn remove_child(&self, rule: &Rc<RuleState>, object: &ObjectHandle, index: usize) {
        self.list_children(rule, object);
        if let Some(list) = &mut *rule.list.borrow_mut() {
            let (child, _) = list.rules.remove(index);
            *child.parent.borrow_mut() = Value::Null;
            list.show();
        }
        rule.parts().borrow_mut().children.remove(index);
        self.rule_changed(rule);
    }

    fn media_text_of(&self, owner: &ObjectHandle) -> String {
        match &owner.borrow().class {
            ObjectClass::CssRule(rule) => rule.prelude(),
            ObjectClass::Sheet(state) => match state.owner {
                Some(node) => rules::media_text(
                    (self.document.borrow().attribute(node, "media")).unwrap_or_default(),
                ),
                None => state.media.borrow().clone(),
            },
            _ => String::new(),
        }
    }

    fn set_media_text(&self, owner: &ObjectHandle, text: &str) {
        let text = if text.contains(['{', '}', ';']) {
            "not all".to_string()
        } else {
            rules::media_text(text)
        };
        if let Some(rule) = Self::css_rule(owner) {
            rule.parts().borrow_mut().header = format!("@media {text}");
            self.rule_changed(&rule);
        } else if let Some(state) = Self::sheet_state(&Value::Object(owner.clone())) {
            match state.owner {
                Some(node) => {
                    (self.document.borrow_mut()).set_attribute(node, "media", text);
                }
                None => {
                    if *state.media.borrow() != text {
                        *state.media.borrow_mut() = text;
                        state.text.take();
                        self.refresh_adopters(&state);
                    }
                }
            }
        }
    }

    fn media_list(&self, owner: &ObjectHandle, kept: &OnceCell<ObjectHandle>) -> Value {
        let list = kept.get_or_init(|| {
            new_object(JsObject::with_prototype(
                Some(self.intrinsics.cssom.media_list.clone()),
                ObjectClass::MediaList(owner.clone()),
            ))
        });
        Value::Object(list.clone())
    }

    fn refresh_adopters(&self, state: &SheetState) {
        for &root in state.adopters.borrow().iter() {
            self.refresh_adopted(root);
        }
    }

    fn css_error<T>(&mut self, name: &str, message: &str) -> Result<T, ScriptError> {
        Err(self.throw_value(dom_exception(name, message)))
    }

    fn call_rule(
        &mut self,
        member: CssomMember,
        rule: &Rc<RuleState>,
        object: &ObjectHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use CssomMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let interface = rule.kind.interface;
        let nested = rule.context == Context::Nested;
        let has_member = match member {
            M::GroupRules | M::InsertRule | M::DeleteRule => rule.inner().is_some(),
            M::RuleStyle | M::SetStyle => rule.kind.styles(),
            M::Media | M::SetMedia => interface == "CSSMediaRule",
            M::RuleSelector | M::SetSelector => {
                matches!(interface, "CSSStyleRule" | "CSSPageRule")
            }
            M::KeyText | M::SetKeyText => interface == "CSSKeyframeRule",
            M::SetName | M::Count | M::AppendRule | M::DeleteKeyframe | M::FindRule => {
                interface == "CSSKeyframesRule"
            }
            _ => true,
        };
        if !has_member {
            return Err(self.type_error("Illegal invocation"));
        }
        let text = |text: String| Ok(Value::String(text.into()));
        match member {
            M::Ignore => Ok(Value::Undefined),
            M::RuleText => text(rule.text()),
            M::RuleType => Ok(Value::Number(f64::from(rule.kind.number))),
            M::ParentRule => Ok(rule.parent.borrow().clone()),
            M::RuleSheet => {
                let mut top = rule.clone();
                loop {
                    let parent = match &*top.parent.borrow() {
                        Value::Object(parent) => Self::css_rule(parent),
                        _ => None,
                    };
                    let Some(parent) = parent else {
                        return Ok(top.sheet.borrow().clone());
                    };
                    top = parent;
                }
            }
            M::GroupRules => {
                self.list_children(rule, object);
                Ok((rule.list.borrow().as_ref())
                    .map_or(Value::Null, |list| Value::Object(list.object.clone())))
            }
            M::Count => Ok(Value::Number(rule.parts().borrow().children.len() as f64)),
            M::ConditionText | M::RuleName => text(rule.prelude()),
            M::SetName => {
                let name = self.coerce_string(first)?;
                let plain = |letter: char| {
                    letter.is_ascii_alphanumeric() || !letter.is_ascii() || "-_".contains(letter)
                };
                if !name.is_empty() && name.chars().all(plain) {
                    rule.parts().borrow_mut().header = format!("@keyframes {name}");
                    self.rule_changed(rule);
                }
                Ok(Value::Undefined)
            }
            M::ScopeStart | M::ScopeEnd => {
                let (start, end) = rules::scope_limits(&rule.prelude());
                let limit = if member == M::ScopeStart { start } else { end };
                Ok(limit.map_or(Value::Null, |limit| Value::String(limit.into())))
            }
            M::LayerNames => Ok(Self::new_array(
                (rule.prelude().split(','))
                    .map(|name| Value::String(name.trim().to_string().into()))
                    .collect(),
            )),
            M::RuleSelector if interface == "CSSPageRule" => text(rule.prelude()),
            M::RuleSelector => text(rules::selector_text(&rule.parts().borrow().header, nested)),
            M::SetSelector => {
                let selector = self.coerce_string(first)?;
                if interface == "CSSStyleRule" && rules::is_selector(&selector, nested) {
                    rule.parts().borrow_mut().header = rules::selector_text(&selector, nested);
                    self.rule_changed(rule);
                }
                Ok(Value::Undefined)
            }
            M::KeyText => text(rules::keyframe_keys(&rule.parts().borrow().header)),
            M::SetKeyText => {
                let key = self.coerce_string(first)?;
                if !rules::is_keyframe_selector(&key) {
                    return self.css_error("SyntaxError", &format!("Failed to set the 'keyText' property on 'CSSKeyframeRule': The key '{key}' is invalid and cannot be parsed."));
                }
                rule.parts().borrow_mut().header = rules::keyframe_keys(&key);
                self.rule_changed(rule);
                Ok(Value::Undefined)
            }
            M::RuleStyle | M::SetStyle => {
                let style = rule.style.get_or_init(|| {
                    Rc::new(NodeHandle {
                        id: self.document_node(),
                        object: object.clone(),
                    })
                });
                if member == M::RuleStyle {
                    return Ok(Value::Style(style.clone()));
                }
                let value = self.coerce_string(first)?;
                self.assign_style(style, "cssText", &value);
                Ok(Value::Undefined)
            }
            M::Media => Ok(self.media_list(object, &rule.media_list)),
            M::SetMedia => {
                let media = self.coerce_string(first)?;
                self.set_media_text(object, &media);
                Ok(Value::Undefined)
            }
            M::InsertRule | M::DeleteRule => {
                let label = if interface == "CSSStyleRule" {
                    interface
                } else {
                    "CSSGroupingRule"
                };
                let method = if member == M::InsertRule {
                    "insertRule"
                } else {
                    "deleteRule"
                };
                let prefix = format!("Failed to execute '{method}' on '{label}': ");
                if arguments.is_empty() {
                    return Err(self
                        .type_error(format!("{prefix}1 argument required, but only 0 present.")));
                }
                if member == M::DeleteRule {
                    let index = self.coerce_uint32(first)? as usize;
                    if index >= rule.parts().borrow().children.len() {
                        return self.css_error("IndexSizeError", &format!("{prefix}the index {index} is greater than the length of the rule list."));
                    }
                    self.remove_child(rule, object, index);
                    return Ok(Value::Undefined);
                }
                let source = self.coerce_string(first)?;
                let source = crate::css::closed(&source);
                let index = match arguments.get(1) {
                    None | Some(Value::Undefined) => 0,
                    Some(index) => self.coerce_uint32(index.clone())? as usize,
                };
                if index > rule.parts().borrow().children.len() {
                    return self.css_error("IndexSizeError", &format!("{prefix}the index {index} must be less than or equal to the length of the rule list."));
                }
                match rules::insertable(&source, rule.inner().unwrap_or(Context::Top)) {
                    Ok(source) => self.insert_child(rule, object, source, index),
                    Err((name, message)) => {
                        return self.css_error(name, &format!("{prefix}{message}"));
                    }
                }
                Ok(Value::Number(index as f64))
            }
            M::AppendRule => {
                let source = self.coerce_string(first)?;
                if let Some(source) = rules::keyframe_rule(&source) {
                    let index = rule.parts().borrow().children.len();
                    self.insert_child(rule, object, source, index);
                }
                Ok(Value::Undefined)
            }
            M::DeleteKeyframe | M::FindRule => {
                let key = rules::keyframe_keys(&self.coerce_string(first)?);
                self.list_children(rule, object);
                let found = rule.list.borrow().as_ref().and_then(|list| {
                    list.rules.iter().enumerate().rev().find_map(|(at, held)| {
                        let header = &held.0.parts().borrow().header;
                        (rules::keyframe_keys(header) == key).then(|| (at, held.1.clone()))
                    })
                });
                Ok(match found {
                    Some((_, child)) if member == M::FindRule => child,
                    None if member == M::FindRule => Value::Null,
                    Some((at, _)) => {
                        self.remove_child(rule, object, at);
                        Value::Undefined
                    }
                    None => Value::Undefined,
                })
            }
            _ => Err(self.type_error("Illegal invocation")),
        }
    }

    fn call_media_list(
        &mut self,
        member: CssomMember,
        owner: &ObjectHandle,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use CssomMember as M;
        let text = self.media_text_of(owner);
        let mut queries = media_queries(&text);
        let first = match (member, arguments.first()) {
            (M::MediaText | M::Count, _) => {
                return Ok(match member {
                    M::Count => Value::Number(queries.len() as f64),
                    _ => Value::String(text.into()),
                });
            }
            (_, Some(first)) => first.clone(),
            (_, None) => {
                return Err(self.type_error("1 argument required, but only 0 present."));
            }
        };
        if member == M::Item {
            let index = self.coerce_uint32(first)? as usize;
            let query = queries.into_iter().nth(index);
            return Ok(query.map_or(Value::Null, |query| Value::String(query.into())));
        }
        let given = match (member, first) {
            (M::SetMediaText, Value::Null) => String::new(),
            (_, first) => self.coerce_string(first)?,
        };
        let medium = rules::media_text(&given);
        match member {
            M::SetMediaText => {
                self.set_media_text(owner, &given);
                return Ok(Value::Undefined);
            }
            M::AppendMedium => {
                if queries.contains(&medium) {
                    return Ok(Value::Undefined);
                }
                queries.push(medium);
            }
            M::DeleteMedium => {
                let count = queries.len();
                queries.retain(|query| *query != medium);
                if queries.len() == count {
                    return self.css_error("NotFoundError", &format!("Failed to execute 'deleteMedium' on 'MediaList': Failed to delete '{given}'."));
                }
            }
            _ => return Err(self.type_error("Illegal invocation")),
        }
        self.set_media_text(owner, &queries.join(", "));
        Ok(Value::Undefined)
    }

    fn insert_rule(
        &mut self,
        state: &SheetState,
        sheet: &Value,
        rule: &str,
        index: usize,
    ) -> Result<usize, ScriptError> {
        let Some(single) = rules::single_rule(rule) else {
            return Err(self.throw_value(dom_exception(
                "SyntaxError",
                &format!("Failed to execute 'insertRule' on 'CSSStyleSheet': Failed to parse the rule '{rule}'."),
            )));
        };
        let imports = |rule: &String| rule.starts_with("@import");
        if imports(&single) && state.owner.is_none() {
            return Err(self.throw_value(dom_exception(
                "SyntaxError",
                "Failed to execute 'insertRule' on 'CSSStyleSheet': Can't insert @import rules into a constructed stylesheet.",
            )));
        }
        let count = self.with_sheet_rules(state, <[String]>::len);
        if index > count {
            return Err(self.throw_value(dom_exception(
                "IndexSizeError",
                &format!(
                    "Failed to execute 'insertRule' on 'CSSStyleSheet': The index provided ({index}) is larger than the maximum index ({count})."
                ),
            )));
        }
        // a sheet has its imports first, then its namespaces, while names of layers stand anywhere
        let rank = |rule: &String| match rule.split([' ', '"', '\'', '(', ';']).next() {
            Some("@import") => Some(0),
            Some("@namespace") => Some(1),
            Some("@layer") if !rule.contains('{') => None,
            _ => Some(2),
        };
        let own = rank(&single);
        let fits = self.with_sheet_rules(state, |rules| {
            let (before, after) = rules.split_at(index);
            let last = |rules: &[String]| rules.iter().rev().find_map(rank);
            let first = after.iter().find_map(rank);
            own.is_none_or(|own| {
                last(before).is_none_or(|it| it <= own)
                    && first.is_none_or(|it| it >= own)
                    && (own != 1 || last(rules) != Some(2))
            })
        });
        if !fits {
            return Err(self.throw_value(dom_exception(
                match own {
                    Some(1) => "InvalidStateError",
                    _ => "HierarchyRequestError",
                },
                "Failed to execute 'insertRule' on 'CSSStyleSheet': Failed to insert the rule.",
            )));
        }
        if let Some(node) = state.owner
            && (self.document.borrow_mut()).insert_cssom_rule(node, index, &single)
        {
            self.refresh_read_rules(state, sheet);
            return Ok(index);
        }
        let mut rules = self.sheet_rule_list(state);
        rules.insert(index, single);
        self.store_rules(state, sheet, rules);
        Ok(index)
    }

    pub(super) fn construct_sheet(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let prototype = match &new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.cssom.sheet.clone(),
        };
        let sheet = self.new_sheet(None, prototype);
        if let (Some(options), Some(state)) = (
            arguments.first().filter(|options| !is_primitive(options)),
            Self::sheet_state(&Value::Object(sheet.clone())),
        ) {
            state
                .disabled
                .set(self.get_property(options, "disabled")?.truthy());
            let media = self.get_property(options, "media")?;
            if !matches!(media, Value::Undefined) {
                let media = self.coerce_string(media)?;
                self.set_media_text(&sheet, &media);
            }
        }
        Ok(Value::Object(sheet))
    }

    pub(super) fn call_cssom(
        &mut self,
        member: CssomMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use CssomMember as M;
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        if matches!(member, M::SheetConstructor | M::RuleConstructor) {
            return Err(self.type_error("Illegal constructor"));
        }
        if member == M::Nothing {
            return Ok(Value::Null);
        }
        if let Value::Object(object) = &this {
            if let Some(rule) = Self::css_rule(object) {
                return self.call_rule(member, &rule, object, &arguments);
            }
            let list = match &object.borrow().class {
                ObjectClass::RuleList(array) => Some(Ok(array.clone())),
                ObjectClass::MediaList(owner) => Some(Err(owner.clone())),
                _ => None,
            };
            match list {
                Some(Err(owner)) => return self.call_media_list(member, &owner, &arguments),
                Some(Ok(array)) if member == M::Count => {
                    return Ok(Value::Number(array.borrow().values.len() as f64));
                }
                Some(Ok(array)) if member == M::Item => {
                    let index = self.coerce_uint32(first)? as usize;
                    return Ok(array
                        .borrow()
                        .values
                        .get(index)
                        .cloned()
                        .unwrap_or(Value::Null));
                }
                _ => {}
            }
        }
        let Some(state) = Self::sheet_state(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        if matches!(
            member,
            M::CssRules | M::InsertRule | M::AddRule | M::DeleteRule | M::RemoveRule
        ) && state
            .owner
            .is_some_and(|node| self.loads_across_origins(node))
        {
            return Err(self.throw_value(dom_exception(
                "SecurityError",
                "Failed to read the 'cssRules' property from 'CSSStyleSheet': Cannot access rules",
            )));
        }
        match member {
            M::CssRules => Ok(self.rule_list(&state, &this)),
            M::InsertRule => {
                let rule = self.coerce_string(first)?;
                let index = match arguments.get(1) {
                    None | Some(Value::Undefined) => 0,
                    Some(index) => self.coerce_uint32(index.clone())? as usize,
                };
                Ok(Value::Number(
                    self.insert_rule(&state, &this, &rule, index)? as f64,
                ))
            }
            M::AddRule => {
                let selector = self.coerce_string(first)?;
                let block = match arguments.get(1) {
                    None | Some(Value::Undefined) => String::new(),
                    Some(block) => self.coerce_string(block.clone())?,
                };
                let length = self.with_sheet_rules(&state, <[String]>::len);
                let index = match arguments.get(2) {
                    None | Some(Value::Undefined) => length,
                    Some(index) => self.coerce_uint32(index.clone())? as usize,
                };
                self.insert_rule(&state, &this, &format!("{selector} {{ {block} }}"), index)?;
                Ok(Value::Number(-1.0))
            }
            M::DeleteRule | M::RemoveRule => {
                let index = match first {
                    Value::Undefined if member == M::RemoveRule => 0,
                    value => self.coerce_uint32(value)? as usize,
                };
                let mut rules = self.sheet_rule_list(&state);
                if index >= rules.len() {
                    return Err(self.throw_value(dom_exception(
                        "IndexSizeError",
                        &format!("Failed to execute 'deleteRule' on 'CSSStyleSheet': The index provided ({index}) is larger than the maximum index ({}).", rules.len().saturating_sub(1)),
                    )));
                }
                rules.remove(index);
                self.store_rules(&state, &this, rules);
                Ok(Value::Undefined)
            }
            M::Replace | M::ReplaceSync => {
                if state.owner.is_some() {
                    let error = dom_exception(
                        "NotAllowedError",
                        "Failed to execute 'replace' on 'CSSStyleSheet': Can't call replace on non-constructed CSSStyleSheets.",
                    );
                    if member == M::Replace {
                        return Ok(Value::Promise(self.rejected_promise_value(error)));
                    }
                    return Err(self.throw_value(error));
                }
                let text = self.coerce_string(first)?;
                // a constructed sheet drops the @import rules it is given
                let rules = split_rules(&text)
                    .into_iter()
                    .filter(|rule| !rule.starts_with("@import"))
                    .collect();
                self.store_rules(&state, &this, rules);
                if member == M::Replace {
                    return Ok(Value::Promise(self.fulfilled_promise(this)));
                }
                Ok(Value::Undefined)
            }
            M::OwnerNode => Ok(state
                .owner
                .map_or(Value::Null, |node| self.node_value(node))),
            M::Disabled => Ok(Value::Bool(match state.owner {
                Some(node) => self.document.borrow().sheet_disabled(node),
                None => state.disabled.get(),
            })),
            M::SetDisabled => {
                let disabled = first.truthy();
                match state.owner {
                    Some(node) => self
                        .document
                        .borrow_mut()
                        .set_sheet_disabled(node, disabled),
                    None if state.disabled.replace(disabled) != disabled => {
                        self.refresh_adopters(&state)
                    }
                    None => {}
                }
                Ok(Value::Undefined)
            }
            M::Media | M::SetMedia => {
                let Value::Object(object) = &this else {
                    return Err(self.type_error("Illegal invocation"));
                };
                if member == M::Media {
                    return Ok(self.media_list(object, &state.media_list));
                }
                let media = self.coerce_string(first)?;
                self.set_media_text(object, &media);
                Ok(Value::Undefined)
            }
            M::Href => Ok(state
                .owner
                .and_then(|node| {
                    let document = self.document.borrow();
                    let element = document.element(node).filter(|el| el.name == "link")?;
                    element.attr("href").map(str::to_string)
                })
                .map_or(Value::Null, |href| {
                    let resolved = self.resolve_document_url(&href);
                    Value::String(resolved.map_or(href, |url| url.to_string()).into())
                })),
            M::Title => Ok(state
                .owner
                .and_then(|node| {
                    self.document
                        .borrow()
                        .attribute(node, "title")
                        .map(str::to_string)
                })
                .map_or(Value::Null, |title| Value::String(title.into()))),
            M::Type => Ok(Value::String("text/css".into())),
            _ => Err(self.type_error("Illegal invocation")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_shadow_trees_release_their_sheets_unless_a_list_or_host_is_held() {
        let document = Document::parse("<body></body>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
            const sheet = new CSSStyleSheet();
            sheet.replaceSync('span { color: red }');
            const tags = new WeakMap();
            for (let i=0; i<100; ++i) {
                const host = document.createElement('div');
                document.body.append(host);
                const root = host.attachShadow({mode:'open'});
                root.adoptedStyleSheets = [sheet];
                if (i % 2 === 0) tags.set(root.adoptedStyleSheets, i);
                if (i === 0) window.keptHost = host;
                if (i === 1) window.keptList = root.adoptedStyleSheets;
                host.remove();
            }
        "#,
            )
            .unwrap();
        runtime.node_ceiling = 0;
        runtime.relieve_memory();
        assert_eq!(runtime.adopted_sheets.len(), 2);
        runtime.execute(r#"
            sheet.replaceSync('span { color: blue }');
            if (tags.get(keptHost.shadowRoot.adoptedStyleSheets) !== 0) throw new Error('lost host');
            if (keptList.pop() !== sheet) throw new Error('lost list');
            keptHost = null;
            keptList = null;
        "#).unwrap();
        runtime.node_ceiling = 0;
        runtime.relieve_memory();
        assert!(runtime.adopted_sheets.is_empty());
    }

    #[test]
    fn sheets_take_rules_from_script_and_style_the_page() {
        let document = crate::dom::Document::parse(
            r#"<html><head><style id="s">.a { color: red }</style></head><body><p class="a b" id="p">x</p><p id="out"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const seen = [];
                const style = document.getElementById("s");
                const sheet = style.sheet;
                seen.push(sheet === style.sheet, sheet instanceof CSSStyleSheet, sheet.ownerNode === style, document.styleSheets.length);
                seen.push(sheet.cssRules.length, sheet.cssRules[0].cssText, sheet.cssRules[0].selectorText, sheet.cssRules[0] instanceof CSSStyleRule);
                seen.push(sheet.insertRule(".b{font-weight:bold}", 1), sheet.cssRules.length, sheet.cssRules[1].type);
                sheet.deleteRule(0);
                seen.push(sheet.cssRules[0].cssText);
                try { sheet.insertRule("not a rule", 0); } catch (error) { seen.push(error.name); }
                for (const [rule, index] of [[".c{}", 9], ["@import 'x.css'", 1], ["@namespace x 'y'", 0]])
                    try { sheet.insertRule(rule, index); } catch (error) { seen.push(error.name); }
                const made = new CSSStyleSheet();
                made.replaceSync(".a { color: blue } @import url(x.css);");
                document.adoptedStyleSheets = [made];
                seen.push(made.cssRules.length, document.adoptedStyleSheets[0] === made, made.ownerNode);
                try { document.adoptedStyleSheets = [made, sheet]; } catch (error) { seen.push(error.name); }
                const fresh = document.createElement("style");
                seen.push(fresh.sheet);
                document.getElementById("out").textContent = seen.join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "true|true|true|1|1|.a { color: red; }|.a|true|1|2|1|.b { font-weight: bold; }|SyntaxError|IndexSizeError|HierarchyRequestError|InvalidStateError|1|true||NotAllowedError|"
            )
        );
        let sheets = document.borrow().stylesheet_sources();
        assert!(
            matches!(&sheets[0], crate::dom::StylesheetSource::Cssom(text) if **text == *".b{font-weight:bold}")
        );
        assert!(
            matches!(&sheets[1], crate::dom::StylesheetSource::Cssom(text) if **text == *".a { color: blue }")
        );
    }

    #[test]
    fn a_sheet_keeps_one_list_of_rules_and_each_rule_in_it() {
        let document = crate::dom::Document::parse(
            r#"<html><head><style id="s">.a { top: 0 } .b { top: 1px } @media print { .c { top: 0 } }</style></head><body></body></html>"#,
        )
        .expect("document should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
                const sheet = document.getElementById("s").sheet;
                const list = sheet.cssRules, [a, b, print] = list;
                b.mark = "kept";
                const seen = [list === sheet.cssRules, print.cssRules === print.cssRules];
                sheet.insertRule(".d { left: 0 }", 1);
                seen.push(list.length, list[0] === a, list[1].selectorText, list[2] === b);
                sheet.deleteRule(0);
                seen.push(list.length, list[0].selectorText, list[2] === print);
                "#,
            )
            .expect("script should run");
        runtime.collect_garbage();
        assert_eq!(
            runtime
                .evaluate_script(
                    "seen.push(sheet.cssRules === list, list[1].mark, list[1].cssText); seen.join('|')"
                )
                .unwrap(),
            "true|true|4|true|.d|true|3|.d|true|true|kept|.b { top: 1px; }"
        );
    }

    #[test]
    fn grouping_rules_list_their_rules_and_conditions() {
        let document = Document::parse_markup(
            r#"<html><head><style id="s">@layer base, theme; @layer base { .a { color: red } @media (min-width: 1px) { .b { color: blue } } } @supports (display: grid) { .c { display: grid } } @container card (min-width: 10px) { .d { color: green } } @keyframes spin { to { opacity: 0 } }</style></head><body><p id="out"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const r = document.getElementById("s").sheet.cssRules;
                const layer = r[1], media = layer.cssRules[1];
                document.getElementById("out").textContent = [
                    r.length, r[0] instanceof CSSLayerStatementRule, r[0].nameList.join("+"),
                    layer instanceof CSSLayerBlockRule, layer.name, layer.cssRules.length, layer.cssRules[0].selectorText,
                    media instanceof CSSMediaRule, media.conditionText, media.media.mediaText, media.media.length, media.cssRules[0].selectorText,
                    r[2] instanceof CSSSupportsRule, r[2].conditionText, r[2].cssRules[0].selectorText,
                    r[3] instanceof CSSContainerRule, r[3] instanceof CSSLayerBlockRule, r[3].cssRules.length,
                    r[4] instanceof CSSKeyframesRule, r[4].name,
                ].join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "5|true|base+theme|true|base|2|.a|true|(min-width: 1px)|(min-width: 1px)|1|.b|true|(display: grid)|.c|true|false|1|true|spin"
            )
        );
    }

    #[test]
    fn scope_and_starting_style_rules_reflect_their_limits_and_rules() {
        let document = Document::parse_markup(
            r#"<html><head><style id="s">@scope (.s) to (.e > p) { .t { height: 1px } } @scope to (.x) { i { color: red } } @starting-style { .u { height: 1px } .v { height: 2px } } @media print { .w { color: red } }</style></head><body><p id="out"></p></body></html>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const r = document.getElementById("s").sheet.cssRules;
                document.getElementById("out").textContent = [
                    r[0] instanceof CSSScopeRule, r[0].start, r[0].end, r[0].cssRules[0].selectorText,
                    r[1].start === null ? "" : "start", r[1].end,
                    r[2] instanceof CSSStartingStyleRule, r[2].cssRules.length,
                    [r[0], r[2], r[3]].every((rule) => rule instanceof CSSGroupingRule),
                    r[3] instanceof CSSConditionRule, r[0] instanceof CSSConditionRule,
                    Object.getOwnPropertyNames(CSSMediaRule.prototype).includes("cssRules"),
                ].join("|");
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|.s|.e > p|.t||.x|true|2|true|true|false|false")
        );
    }

    #[test]
    fn detached_html_document_style_element_has_live_sheet() {
        let document = Rc::new(RefCell::new(
            Document::parse_markup("<p id='out'></p>").expect("markup parses"),
        ));
        let mut runtime = ScriptRuntime::with_resources(
            document.clone(),
            ResourceBundle::default(),
            AppUrl::parse("https://app.ceri.invalid/").expect("base URL"),
        );
        runtime
            .execute(
                r#"
                const doc = document.implementation.createHTMLDocument("");
                const style = doc.createElement("style");
                doc.head.appendChild(style);
                const sheet = style.sheet;
                const idx = sheet.insertRule(".detached { color: red }", 0);
                document.getElementById("out").textContent = [
                    sheet !== null,
                    sheet instanceof CSSStyleSheet,
                    idx,
                    sheet.cssRules.length,
                ].join("|");
                "#,
            )
            .expect("createHTMLDocument style.sheet should succeed");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|true|0|1")
        );
    }
}
