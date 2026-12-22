// DOMParser, which parses markup into a document of its own beside the page's, and
// XMLSerializer, which writes a node back out as markup

use super::object::{JsObject, ObjectClass, ObjectHandle, Property, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkupMember {
    Parser,
    ParseFromString,
    Serializer,
    SerializeToString,
    CreateHtmlDocument,
    CreateDocument,
    CreateDocumentType,
    HasFeature,
    NamedNodeMapGetNamedItem,
    NamedNodeMapGetNamedItemNs,
    NamedNodeMapItem,
}

pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) {
    for (name, constructor, method, method_name, length) in [
        (
            "DOMParser",
            MarkupMember::Parser,
            MarkupMember::ParseFromString,
            "parseFromString",
            2,
        ),
        (
            "XMLSerializer",
            MarkupMember::Serializer,
            MarkupMember::SerializeToString,
            "serializeToString",
            1,
        ),
    ] {
        let prototype = new_object(JsObject::with_prototype(
            Some(object_prototype.clone()),
            ObjectClass::Ordinary,
        ));
        let function = build.function(Native::Markup(method), method_name, length);
        prototype.borrow_mut().define(
            method_name.to_string(),
            Property::hidden(Value::Object(function)),
        );
        prototype.borrow_mut().define(
            "@@toStringTag".to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::String(name.into()))
            },
        );
        let constructor = build.constructor(Native::Markup(constructor), name, 0, &prototype);
        globals.push((name, Value::Object(constructor)));
    }
}

impl ScriptRuntime {
    pub(super) fn construct_markup(&mut self, new_target: Value) -> Result<Value, ScriptError> {
        let prototype = self.prototype_from_constructor(&new_target)?;
        Ok(Value::Object(new_object(JsObject::with_prototype(
            Some(prototype),
            ObjectClass::Ordinary,
        ))))
    }

    pub(super) fn call_markup(
        &mut self,
        member: MarkupMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            MarkupMember::Parser | MarkupMember::Serializer => {
                Err(self.type_error("Failed to construct: Please use the 'new' operator"))
            }
            _ if is_primitive(&this) => Err(self.type_error("Illegal invocation")),
            MarkupMember::ParseFromString => {
                let source = self.coerce_string(first)?;
                let kind =
                    self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                let html = match kind.as_str() {
                    "text/html" => true,
                    "text/xml" | "application/xml" | "application/xhtml+xml" | "image/svg+xml" => {
                        false
                    }
                    _ => {
                        return Err(self.type_error(format!(
                            "Failed to execute 'parseFromString' on 'DOMParser': The provided value '{kind}' is not a valid enum value of type DOMParserSupportedType."
                        )));
                    }
                };
                let parsed = self.document.borrow_mut().parse_document(&source, html);
                // markup that does not parse yields a document holding a parsererror element
                let root = match parsed {
                    Ok(root) => root,
                    Err(error) => {
                        let report = format!("<parsererror>{}</parsererror>", error.message);
                        let reparsed = self.document.borrow_mut().parse_document(&report, false);
                        reparsed.map_err(|error| self.type_error(error.message))?
                    }
                };
                Ok(self.node_value(root))
            }
            MarkupMember::SerializeToString => {
                let node = match first.resolve() {
                    Value::Element(handle) => handle.id,
                    Value::Document => self.document_node(),
                    _ => {
                        return Err(self.type_error(
                            "Failed to execute 'serializeToString' on 'XMLSerializer': parameter 1 is not of type 'Node'.",
                        ));
                    }
                };
                Ok(Value::String(
                    self.document.borrow().outer_html(node).into(),
                ))
            }
            MarkupMember::CreateHtmlDocument => {
                let title = match first {
                    Value::Undefined => None,
                    other => Some(self.coerce_string(other)?),
                };
                let source = if title.is_some() {
                    "<!doctype html><html><head><title></title></head><body></body></html>"
                } else {
                    "<!doctype html><html><head></head><body></body></html>"
                };
                let parsed = self.document.borrow_mut().parse_document(source, true);
                let root = parsed.map_err(|error| self.type_error(error.message))?;
                if let Some(title) = title {
                    let mut doc = self.document.borrow_mut();
                    let title_id = doc.descendants(root).find(|&id| {
                        doc.element(id)
                            .is_some_and(|element| element.name == "title")
                    });
                    if let Some(title_id) = title_id {
                        let text_id = doc.create_text(title);
                        let _ = doc.append_child(title_id, text_id);
                    }
                }
                Ok(self.node_value(root))
            }
            MarkupMember::CreateDocument => {
                let ns = match first {
                    Value::Undefined | Value::Null => String::new(),
                    other => self.coerce_string(other)?,
                };
                let qname = match arguments.get(1).cloned().unwrap_or(Value::Undefined) {
                    Value::Undefined | Value::Null => String::new(),
                    other => self.coerce_string(other)?,
                };
                if qname
                    .chars()
                    .any(|ch| ch.is_whitespace() || "<>&\"'".contains(ch))
                {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        "Failed to execute 'createDocument' on 'DOMImplementation': invalid qualified name",
                    )));
                }
                let source = if qname.is_empty() {
                    String::new()
                } else if ns.is_empty() {
                    format!("<{qname}/>")
                } else {
                    let escaped_ns = ns
                        .replace('&', "&amp;")
                        .replace('"', "&quot;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;");
                    if let Some((prefix, _)) = qname.split_once(':') {
                        format!("<{qname} xmlns:{prefix}=\"{escaped_ns}\"/>")
                    } else {
                        format!("<{qname} xmlns=\"{escaped_ns}\"/>")
                    }
                };
                let parsed = self.document.borrow_mut().parse_document(&source, false);
                let root = parsed.map_err(|error| self.type_error(error.message))?;
                Ok(self.node_value(root))
            }
            MarkupMember::CreateDocumentType => {
                let qname = self.coerce_string(first)?;
                if qname.is_empty()
                    || qname
                        .chars()
                        .any(|ch| ch.is_whitespace() || "<>&\"'".contains(ch))
                {
                    return Err(self.throw_value(dom_exception(
                        "InvalidCharacterError",
                        "Failed to execute 'createDocumentType' on 'DOMImplementation': invalid qualified name",
                    )));
                }
                let public_id = self.coerce_string(
                    arguments
                        .get(1)
                        .cloned()
                        .unwrap_or(Value::String("".into())),
                )?;
                let system_id = self.coerce_string(
                    arguments
                        .get(2)
                        .cloned()
                        .unwrap_or(Value::String("".into())),
                )?;
                let doctype = plain_object([
                    ("name".to_string(), Value::String(qname.clone().into())),
                    ("publicId".to_string(), Value::String(public_id.into())),
                    ("systemId".to_string(), Value::String(system_id.into())),
                    ("nodeType".to_string(), Value::Number(10.0)),
                    ("nodeName".to_string(), Value::String(qname.into())),
                ]);
                Ok(self.host_object(doctype, "DocumentType"))
            }
            MarkupMember::HasFeature => Ok(Value::Bool(true)),
            MarkupMember::NamedNodeMapGetNamedItem | MarkupMember::NamedNodeMapGetNamedItemNs => {
                let target = if matches!(member, MarkupMember::NamedNodeMapGetNamedItemNs) {
                    self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?
                } else {
                    self.coerce_string(first)?
                };
                let len = self
                    .get_property(&this, "length")?
                    .number()
                    .unwrap_or(0.0)
                    .max(0.0) as usize;
                for index in 0..len {
                    let item = self.get_property(&this, &index.to_string())?;
                    if let Value::String(attr_name) = self.get_property(&item, "name")?
                        && attr_name.as_ref() == target
                    {
                        return Ok(item);
                    }
                }
                Ok(Value::Null)
            }
            MarkupMember::NamedNodeMapItem => {
                let len = self
                    .get_property(&this, "length")?
                    .number()
                    .unwrap_or(0.0)
                    .max(0.0) as usize;
                let index = self.coerce_number(first)?;
                if index.is_finite() && index >= 0.0 && (index as usize) < len {
                    self.get_property(&this, &(index as usize).to_string())
                } else {
                    Ok(Value::Null)
                }
            }
        }
    }

    // document.open, write, writeln and close, for a document a script made: what has been
    // written since it was opened is parsed again as a whole each time, which leaves the
    // tree a parser fed piece by piece would have built
    pub(super) fn write_document(
        &mut self,
        root: NodeId,
        made_by_script: bool,
        name: &str,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if name == "close" {
            self.document_writes.remove(&root);
            return Ok(Value::Undefined);
        }
        // the page's own document is left as it is: nothing here can put markup where its
        // parser stands or build the page anew, and a script that goes on is worth more
        // than one that stops
        if !made_by_script {
            self.push_console_entry(
                "warn",
                format!("document.{name} does nothing on the page's own document"),
            );
            return Ok(match name {
                "open" => Value::Document,
                _ => Value::Undefined,
            });
        }
        let mut source = match name {
            "open" => String::new(),
            _ => self.document_writes.remove(&root).unwrap_or_default(),
        };
        if name != "open" {
            for argument in arguments {
                source.push_str(&self.coerce_string(argument.clone())?);
            }
            if name == "writeln" {
                source.push('\n');
            }
        }
        let parsed = {
            let mut document = self.document.borrow_mut();
            for child in document.children(root).to_vec() {
                document.remove(child);
            }
            match name {
                "open" => Ok(()),
                _ => document.parse_document(&source, true).map(|parsed| {
                    for child in document.children(parsed).to_vec() {
                        document.remove(child);
                        let _ = document.append_child(root, child);
                    }
                }),
            }
        };
        parsed.map_err(|error| self.type_error(error.message))?;
        self.document_writes.insert(root, source);
        Ok(match name {
            "open" => self.node_value(root),
            _ => Value::Undefined,
        })
    }

    pub(super) fn attr_object(&self, name: &str, value: &str, owner: Value) -> Value {
        let attr = self.object_from_entries(vec![
            ("name".to_string(), Value::String(name.into())),
            ("nodeName".to_string(), Value::String(name.into())),
            ("localName".to_string(), Value::String(name.into())),
            ("value".to_string(), Value::String(value.into())),
            ("nodeValue".to_string(), Value::String(value.into())),
            ("textContent".to_string(), Value::String(value.into())),
            ("nodeType".to_string(), Value::Number(2.0)),
            ("namespaceURI".to_string(), Value::Null),
            ("prefix".to_string(), Value::Null),
            ("specified".to_string(), Value::Bool(true)),
            ("ownerElement".to_string(), owner),
        ]);
        self.host_object(attr, "Attr")
    }

    pub(super) fn named_node_map_object(
        &self,
        attrs: Vec<(String, String)>,
        owner: Value,
    ) -> Value {
        let len = attrs.len();
        let mut map = JsObject::with_prototype(
            Some(self.intrinsics.hosts["NamedNodeMap"].clone()),
            ObjectClass::Ordinary,
        );
        for (index, (name, value)) in attrs.into_iter().enumerate() {
            let attr = self.attr_object(&name, &value, owner.clone());
            map.define(index.to_string(), Property::data(attr.clone()));
            if !matches!(
                name.as_str(),
                "length" | "item" | "getNamedItem" | "getNamedItemNS" | "@@iterator"
            ) && name.parse::<usize>().is_err()
            {
                map.define(name, Property::hidden(attr));
            }
        }
        map.define(
            "length".to_string(),
            Property {
                writable: false,
                ..Property::hidden(Value::Number(len as f64))
            },
        );
        Value::Object(new_object(map))
    }

    pub(super) fn dom_implementation_object(&self) -> Value {
        if let Some(existing) = self.dom_implementation.borrow().as_ref() {
            return existing.clone();
        }
        // the methods belong to the prototype, where a script that replaces one on the
        // object still finds the original
        let prototype = self.intrinsics.hosts["DOMImplementation"].clone();
        for (name, member, length) in [
            ("createHTMLDocument", MarkupMember::CreateHtmlDocument, 0),
            ("createDocument", MarkupMember::CreateDocument, 2),
            ("createDocumentType", MarkupMember::CreateDocumentType, 3),
            ("hasFeature", MarkupMember::HasFeature, 0),
        ] {
            let method = self.native_function(Native::Markup(member), name, length);
            prototype
                .borrow_mut()
                .define(name.to_string(), Property::hidden(method));
        }
        let value = self.host_object(plain_object([]), "DOMImplementation");
        *self.dom_implementation.borrow_mut() = Some(value.clone());
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsed_documents_answer_like_the_page_document() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const parsed = new DOMParser().parseFromString("<title>Notes</title><p id='a' class='x'>one</p><p class='x'>two</p>", "text/html");
                const seen = [
                    parsed instanceof Document,
                    parsed.title,
                    parsed.body.children.length,
                    parsed.getElementById("a").textContent,
                    parsed.querySelectorAll(".x").length,
                    parsed.documentElement.tagName,
                    parsed.head.firstChild.tagName,
                    parsed.getElementById("a").ownerDocument === parsed,
                    document.getElementById("a") === null,
                ];
                const svg = new DOMParser().parseFromString("<svg xmlns='http://www.w3.org/2000/svg'><circle r='2'/></svg>", "image/svg+xml");
                seen.push(svg.documentElement.tagName, svg.querySelector("circle").getAttribute("r"));
                const made = parsed.createElement("em");
                made.textContent = "moved";
                parsed.body.append(made);
                document.getElementById("out").append(document.adoptNode(parsed.querySelector("em")));
                seen.push(new XMLSerializer().serializeToString(parsed.getElementById("a")));
                try { new DOMParser().parseFromString("", "text/plain"); } catch (error) { seen.push(error.name); }
                document.getElementById("out").setAttribute("data-seen", seen.join("|"));
                "#,
            )
            .expect("script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document
                .borrow()
                .element(out)
                .and_then(|element| element.attr("data-seen")),
            Some(
                "true|Notes|2|one|2|HTML|TITLE|true|true|svg|2|<p id=\"a\" class=\"x\">one</p>|TypeError"
            )
        );
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("moved")
        );
    }

    #[test]
    fn dom_implementation_creates_html_xml_and_doctype_nodes() {
        let document =
            crate::dom::Document::parse(r#"<p id="out"></p>"#).expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                const impl = document.implementation;
                const d1 = impl.createHTMLDocument("Title One");
                const d2 = impl.createHTMLDocument();
                const xml = impl.createDocument("http://www.w3.org/2000/svg", "svg", null);
                const dt = impl.createDocumentType("html", "", "");
                document.getElementById("out").textContent = [
                    impl === document.implementation,
                    impl instanceof DOMImplementation,
                    impl.hasFeature("HTML", "2.0"),
                    d1 instanceof Document,
                    d1.title,
                    d2.querySelector("title") === null,
                    xml.documentElement.tagName,
                    dt instanceof DocumentType,
                    dt.name,
                    dt.nodeType,
                ].join("|");
                "#,
            )
            .expect("dom implementation script should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some("true|true|true|true|Title One|true|svg|true|html|10")
        );
    }
}
